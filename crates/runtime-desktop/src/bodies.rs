//! Discord builds a message's body from markup it parsed when the row's view
//! data was made, so its renderer can't draw another string.

mod markdown;

use std::{
   cell::Cell,
   ffi::c_void,
   sync::{
      Arc,
      LazyLock,
      OnceLock,
      RwLock,
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   BodyStyle,
   Decoration,
   MessageBody,
   MessageVersion,
};
use phoenix_sigs::locate::{
   header,
   message,
};

use self::markdown::{
   Marks,
   Piece,
};
use crate::{
   accessories::{
      argb_to_rgba,
      invalidate_discord_windows,
   },
   cache::{
      BoundedCache,
      batch,
   },
   discord::{
      RawVec,
      host_vec,
   },
   gpui::{
      self,
      SharedString,
   },
};

const DELETED_TEXT_ARGB: u32 = 0xFFF2_3F43;
const DELETED_STRONG_ARGB: u32 = 0xFFBE_3535;
const DELETED_WASH_ARGB: u32 = 0x26F0_4747;
const LINK_DARK_ARGB: u32 = 0xFF00_A8FC;
const LINK_LIGHT_ARGB: u32 = 0xFF00_67E0;
const CODE_DARK_ARGB: u32 = 0xFF2B_2D31;
const CODE_LIGHT_ARGB: u32 = 0xFFEB_EDEF;
const FALLBACK_TEXT_RGBA: u32 = 0xDBDE_E1FF;
const CODE_FONT: &str = "gg sans mono";
const BOLD_WEIGHT: f32 = 700.0;
const DISPLAY_FLEX: u8 = 1;
const FLEX_WRAP: u8 = 1;
const ALIGN_BASELINE: u8 = 5;
const EDITED: &str = "(edited)";
const MAX_VERSIONS: usize = 50;
const MAX_CACHE_ENTRIES: usize = 8192;
const CONTENT_ARGS: usize = 10;

type NodeNewFn = unsafe extern "C" fn() -> *mut c_void;
type NodeFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type ChildNodeFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
/// Takes the color as `0xRRGGBBAA`.
type TextColorFn = unsafe extern "C" fn(*mut c_void, u32) -> *mut c_void;
/// Moves the text in.
type PushTextFn = unsafe extern "C" fn(*mut c_void, *mut SharedString) -> *mut c_void;
/// May swap the node in its slot for a copy, which it then styles.
type StyleMutFn = unsafe extern "C" fn(*mut *mut c_void) -> *mut u8;
/// Moves both strings in.
type EditedLabelFn = unsafe extern "C" fn(*mut RawVec, *mut RawVec, *const c_void) -> *mut c_void;
type ContentFn = unsafe extern "C" fn(
   usize,
   usize,
   *const c_void,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
) -> *mut c_void;

struct Nodes {
   new:          NodeNewFn,
   flex:         NodeFn,
   flex_col:     NodeFn,
   child:        ChildNodeFn,
   color:        TextColorFn,
   push:         PushTextFn,
   style_mut:    StyleMutFn,
   edited_label: EditedLabelFn,
}

static NODES: OnceLock<Nodes> = OnceLock::new();
static CONTENT: OnceLock<ContentFn> = OnceLock::new();

#[derive(Clone, Copy)]
struct Rendering {
   message_id:        u64,
   default_text_rgba: Option<u32>,
}

thread_local! {
   static RENDERING: Cell<Option<Rendering>> = const { Cell::new(None) };
}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let (nodes, site) = match locate(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("desktop bodies: {err}, drawing no earlier versions");
         return;
      },
   };
   if NODES.set(nodes).is_err() {
      return;
   }
   // SAFETY: runs from `prepare` before Discord's threads reach the builder,
   // and the detour takes the content call's arguments, which the locator
   // counted.
   let content = unsafe {
      crate::hook_call::<ContentFn>(
         image,
         site,
         content_detour as *const () as usize,
         "desktop bodies",
      )
   };
   if let Some(content) = content {
      let _ = CONTENT.set(content);
      log::info!("desktop bodies: earlier versions drawn above the content called @ {site:#x}");
   }
}

fn locate(ix: &crate::located::LazyIndex<'_>) -> Result<(Nodes, usize), String> {
   let row = crate::located::MESSAGE_ROW.get(ix)?;
   let body = crate::located::get("message::message_body", || {
      message::message_body(ix, row.func)
   })?;
   let found = crate::located::get("message::body_nodes", || message::body_nodes(ix, &body))?;
   if found.content_arity.is_none_or(|arity| arity > CONTENT_ARGS) {
      return Err(format!("the content call reads {:?} arguments", found.content_arity));
   }
   let header = crate::located::get("header::message_header", || header::message_header(ix))?;
   let text = crate::located::get("header::node_text", || header::node_text(ix, &header))?;
   // SAFETY: decoded from Discord's own calls with these signatures: nothing;
   // a handle, twice; two handles; a handle and a packed color; a handle and
   // the text's address; the handle's slot; two strings' addresses and the
   // context.
   let nodes = unsafe {
      Nodes {
         new:          std::mem::transmute::<usize, NodeNewFn>(text.new),
         flex:         std::mem::transmute::<usize, NodeFn>(found.column[0]),
         flex_col:     std::mem::transmute::<usize, NodeFn>(found.column[1]),
         child:        std::mem::transmute::<usize, ChildNodeFn>(header.child_node),
         color:        std::mem::transmute::<usize, TextColorFn>(text.color),
         push:         std::mem::transmute::<usize, PushTextFn>(text.push),
         style_mut:    std::mem::transmute::<usize, StyleMutFn>(found.style_mut),
         edited_label: std::mem::transmute::<usize, EditedLabelFn>(found.edited_label),
      }
   };
   Ok((nodes, found.content))
}

pub fn building_with_versions<R>(
   message_id: u64,
   default_text_rgba: Option<u32>,
   build: impl FnOnce() -> R,
) -> R {
   let outer = RENDERING.replace(Some(Rendering {
      message_id,
      default_text_rgba,
   }));
   let out = build();
   RENDERING.set(outer);
   out
}

unsafe extern "C" fn content_detour(
   message: usize,
   a1: usize,
   context: *const c_void,
   a3: usize,
   s0: usize,
   s1: usize,
   s2: usize,
   s3: usize,
   s4: usize,
   s5: usize,
) -> *mut c_void {
   let Some(original) = CONTENT.get() else {
      return std::ptr::null_mut();
   };
   // SAFETY: the content call's own arguments, forwarded verbatim.
   let drawn = unsafe { original(message, a1, context, a3, s0, s1, s2, s3, s4, s5) };
   let Some(rendering) = RENDERING.take() else {
      return drawn;
   };
   // SAFETY: runs inside the body builder, which made `drawn` and `context`.
   unsafe { versions_above(drawn, rendering, context) }
}

#[derive(PartialEq, Eq)]
enum Entry {
   Pending,
   Ready(Option<Arc<MessageBody>>),
}

static CACHE: LazyLock<RwLock<BoundedCache<Entry>>> =
   LazyLock::new(|| RwLock::new(BoundedCache::new(MAX_CACHE_ENTRIES)));
static WORKER_TX: OnceLock<mpsc::Sender<u64>> = OnceLock::new();

fn active() -> bool {
   phoenix_runtime::wasm_decorates(Decoration::MessageBody)
}

pub fn redecorate(message_id: Option<u64>) {
   if let Ok(mut map) = CACHE.write() {
      match message_id {
         Some(id) => map.remove(id),
         None => map.clear(),
      }
   }
   invalidate_discord_windows();
}

fn body_of(message_id: u64) -> Option<Arc<MessageBody>> {
   if message_id == 0 || !active() {
      return None;
   }
   if let Some(entry) = CACHE.read().ok()?.get(message_id) {
      return match entry {
         Entry::Ready(body) => body.clone(),
         Entry::Pending => None,
      };
   }
   let queue = CACHE.write().is_ok_and(|mut map| {
      if map.contains_key(message_id) {
         return false;
      }
      map.insert(message_id, Entry::Pending);
      true
   });
   if queue {
      let _ = worker().send(message_id);
   }
   None
}

fn worker() -> &'static mpsc::Sender<u64> {
   WORKER_TX.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-msg-body".to_owned())
         .spawn(move || {
            while let Ok(id) = rx.recv() {
               let mut changed = false;
               for mid in batch(id, &rx) {
                  let Some(revision) = CACHE.read().ok().and_then(|map| {
                     matches!(map.get(mid), Some(Entry::Pending))
                        .then(|| map.revision(mid))
                        .flatten()
                  }) else {
                     continue;
                  };
                  let body = phoenix_runtime::wasm_message_body(mid)
                     .filter(|body| !body.versions.is_empty() || body.style != BodyStyle::Normal)
                     .map(Arc::new);
                  let drawn = body.is_some();
                  let stored = CACHE
                     .write()
                     .is_ok_and(|mut map| map.replace_at(mid, revision, Entry::Ready(body)).is_some());
                  changed |= stored && drawn;
               }
               if changed {
                  invalidate_discord_windows();
               }
            }
         });
      tx
   })
}

pub fn text_tint(message_id: u64) -> Option<u32> {
   body_of(message_id)
      .filter(|body| body.style == BodyStyle::DeletedText)
      .map(|_| DELETED_TEXT_ARGB)
}

pub fn row_wash(message_id: u64) -> Option<u32> {
   body_of(message_id)
      .filter(|body| body.style == BodyStyle::DeletedOverlay)
      .map(|_| DELETED_WASH_ARGB)
}

struct Palette {
   text_rgba:   u32,
   strong_rgba: u32,
   link_rgba:   u32,
   code_argb:   u32,
}

impl Palette {
   fn of(text_rgba: u32, deleted: bool) -> Self {
      let dark = is_dark_theme_text(text_rgba);
      let (text, strong, link) = if deleted {
         let text = argb_to_rgba(DELETED_TEXT_ARGB);
         let strong = argb_to_rgba(DELETED_STRONG_ARGB);
         (text, strong, strong)
      } else {
         let link = if dark { LINK_DARK_ARGB } else { LINK_LIGHT_ARGB };
         (text_rgba, text_rgba, argb_to_rgba(link))
      };
      Self {
         text_rgba:   dimmed(text, dark),
         strong_rgba: dimmed(strong, dark),
         link_rgba:   dimmed(link, dark),
         code_argb:   if dark { CODE_DARK_ARGB } else { CODE_LIGHT_ARGB },
      }
   }

   const fn of_marks(&self, marks: Marks) -> u32 {
      if marks.link {
         self.link_rgba
      } else if marks.bold {
         self.strong_rgba
      } else {
         self.text_rgba
      }
   }
}

/// # Safety
///
/// Runs inside the body builder, on Discord's render thread, where `drawn`
/// was just made and `context` is the label's context or null.
unsafe fn versions_above(
   drawn: *mut c_void,
   rendering: Rendering,
   context: *const c_void,
) -> *mut c_void {
   let Some(nodes) = NODES.get() else {
      return drawn;
   };
   let Some(found) = body_of(rendering.message_id).filter(|found| !found.versions.is_empty())
   else {
      return drawn;
   };
   let deleted = found.style == BodyStyle::DeletedText;
   let palette = Palette::of(rendering.default_text_rgba.unwrap_or(FALLBACK_TEXT_RGBA), deleted);
   // SAFETY: the node calls take and return live handles, consuming what they
   // are given.
   unsafe {
      let mut column = (nodes.flex_col)((nodes.flex)((nodes.new)()));
      if column.is_null() {
         return drawn;
      }
      let skip = found.versions.len().saturating_sub(MAX_VERSIONS);
      for version in &found.versions[skip..] {
         let line = version_line(nodes, version, &palette, context, deleted);
         if !line.is_null() {
            column = (nodes.child)(column, line);
         }
         if column.is_null() {
            return drawn;
         }
      }
      if drawn.is_null() {
         column
      } else {
         (nodes.child)(column, drawn)
      }
   }
}

/// # Safety
///
/// As [`versions_above`].
unsafe fn version_line(
   nodes: &Nodes,
   version: &MessageVersion,
   palette: &Palette,
   context: *const c_void,
   deleted: bool,
) -> *mut c_void {
   // SAFETY: as `versions_above`. Texts are `Arc<str>`s on Discord's heap, and
   // the label's strings come from its allocator, all freed by Discord with
   // the nodes they move into.
   unsafe {
      let mut line = (nodes.new)();
      let flowing = try_style(nodes, &mut line, |s| {
         s.set(s.at.display, DISPLAY_FLEX);
         s.set(s.at.flex_wrap, FLEX_WRAP);
         s.set(s.at.align_items, ALIGN_BASELINE);
      });
      if line.is_null() {
         return line;
      }
      if flowing {
         for piece in markdown::pieces(&version.content) {
            let node = piece_node(nodes, &piece, palette);
            if !node.is_null() {
               line = (nodes.child)(line, node);
            }
            if line.is_null() {
               return line;
            }
         }
      } else {
         line = push_text(nodes, (nodes.color)(line, palette.text_rgba), &version.content);
      }
      if line.is_null() || context.is_null() {
         return line;
      }
      let gap = text_node(nodes, " ", palette.text_rgba);
      if !gap.is_null() {
         line = (nodes.child)(line, gap);
      }
      let label = edited_label(nodes, version, palette, context, deleted);
      if line.is_null() || label.is_null() {
         line
      } else {
         (nodes.child)(line, label)
      }
   }
}

/// Discord's `(edited)` label with when `version` was replaced as its tooltip,
/// in the version's color when `deleted`.
///
/// # Safety
///
/// As [`versions_above`]; `context` is the label's context.
unsafe fn edited_label(
   nodes: &Nodes,
   version: &MessageVersion,
   palette: &Palette,
   context: *const c_void,
   deleted: bool,
) -> *mut c_void {
   let tooltip = local_time(version.edited_at);
   // SAFETY: as `versions_above`; both strings come from Discord's allocator
   // and move into the label.
   unsafe {
      let mut tooltip = host_vec(tooltip.as_ptr(), tooltip.len());
      let mut label_text = host_vec(EDITED.as_ptr(), EDITED.len());
      let label = (nodes.edited_label)(&raw mut tooltip, &raw mut label_text, context);
      if deleted && !label.is_null() {
         (nodes.color)(label, palette.text_rgba)
      } else {
         label
      }
   }
}

/// # Safety
///
/// As [`versions_above`].
unsafe fn piece_node(nodes: &Nodes, piece: &Piece, palette: &Palette) -> *mut c_void {
   // SAFETY: as `versions_above`.
   unsafe {
      match piece {
         Piece::Break => {
            let mut node = (nodes.new)();
            try_style(nodes, &mut node, |s| {
               s.length(s.at.size[0], gpui::W_FULL);
               s.length(s.at.size[1], gpui::gpui_px(0.0));
            });
            node
         },
         Piece::Word(text, marks) => {
            let mut node = (nodes.color)((nodes.new)(), palette.of_marks(*marks));
            if marks.bold || marks.code {
               try_style(nodes, &mut node, |s| {
                  if let Some(weight) = s.at.font_weight.filter(|_| marks.bold) {
                     s.float(weight, BOLD_WEIGHT);
                  }
                  if marks.code {
                     s.solid_background(gpui::argb_to_hsla(palette.code_argb));
                     s.lengths(&s.at.corner_radii, gpui::gpui_px(4.0));
                     s.pad_xy(3.0, 0.0);
                     s.shared_string(s.at.font_family, SharedString::from_static(CODE_FONT));
                  }
               });
            }
            push_text(nodes, node, text)
         },
      }
   }
}

/// # Safety
///
/// As [`versions_above`].
unsafe fn text_node(nodes: &Nodes, text: &str, rgba: u32) -> *mut c_void {
   // SAFETY: as `versions_above`.
   unsafe { push_text(nodes, (nodes.color)((nodes.new)(), rgba), text) }
}

/// # Safety
///
/// As [`versions_above`].
unsafe fn push_text(nodes: &Nodes, node: *mut c_void, text: &str) -> *mut c_void {
   if node.is_null() {
      return node;
   }
   let mut text = SharedString::from_str(text);
   // SAFETY: as `versions_above`; the text moves into the node.
   unsafe { (nodes.push)(node, &raw mut text) }
}

/// # Safety
///
/// As [`versions_above`]; `node` is a live handle or null.
unsafe fn try_style(nodes: &Nodes, node: &mut *mut c_void, f: impl FnOnce(&gpui::Style)) -> bool {
   if node.is_null() || !gpui::located() {
      return false;
   }
   // SAFETY: as `versions_above`; `style_mut` returns the node's live style.
   unsafe { gpui::try_style_refinement((nodes.style_mut)(node), f) }
}

fn dimmed(rgba: u32, dark: bool) -> u32 {
   if dark {
      at_80_percent_brightness(rgba)
   } else {
      at_half_opacity(rgba)
   }
}

fn is_dark_theme_text(rgba: u32) -> bool {
   let [r, g, b, _] = rgba.to_be_bytes();
   u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114 > 127_500
}

fn at_80_percent_brightness(rgba: u32) -> u32 {
   let [r, g, b, a] = rgba.to_be_bytes();
   let dim = |channel: u8| u8::try_from(u32::from(channel) * 4 / 5).unwrap_or(channel);
   u32::from_be_bytes([dim(r), dim(g), dim(b), a])
}

const fn at_half_opacity(rgba: u32) -> u32 {
   let [r, g, b, a] = rgba.to_be_bytes();
   u32::from_be_bytes([r, g, b, a / 2])
}

fn local_time(at_ms: u64) -> String {
   const DAYS: [&str; 7] = [
      "Sunday",
      "Monday",
      "Tuesday",
      "Wednesday",
      "Thursday",
      "Friday",
      "Saturday",
   ];
   const MONTHS: [&str; 12] = [
      "January",
      "February",
      "March",
      "April",
      "May",
      "June",
      "July",
      "August",
      "September",
      "October",
      "November",
      "December",
   ];
   let Some(time) = local(at_ms) else {
      return String::new();
   };
   let hour12 = match time.hour % 12 {
      0 => 12,
      hour => hour,
   };
   format!(
      "{}, {} {}, {} at {hour12}:{:02} {}",
      DAYS.get(usize::from(time.weekday_from_sunday)).unwrap_or(&""),
      MONTHS
         .get(usize::from(time.month_from_one.saturating_sub(1)))
         .unwrap_or(&""),
      time.day,
      time.year,
      time.minute,
      if time.hour < 12 { "AM" } else { "PM" },
   )
}

struct LocalTime {
   year:                u16,
   month_from_one:      u16,
   day:                 u16,
   weekday_from_sunday: u16,
   hour:                u16,
   minute:              u16,
}

#[cfg(windows)]
fn local(at_ms: u64) -> Option<LocalTime> {
   /// 100 ns ticks from 1601 to 1970.
   const UNIX_EPOCH: u64 = 116_444_736_000_000_000;

   #[repr(C)]
   struct SystemTime {
      year:         u16,
      month:        u16,
      day_of_week:  u16,
      day:          u16,
      hour:         u16,
      minute:       u16,
      second:       u16,
      milliseconds: u16,
   }

   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn FileTimeToSystemTime(file_time: *const u64, out: *mut SystemTime) -> i32;
      fn SystemTimeToTzSpecificLocalTime(
         zone: *const c_void,
         utc: *const SystemTime,
         out: *mut SystemTime,
      ) -> i32;
   }

   let ticks = at_ms.checked_mul(10_000)?.checked_add(UNIX_EPOCH)?;
   let blank = || {
      SystemTime {
         year:         0,
         month:        0,
         day_of_week:  0,
         day:          0,
         hour:         0,
         minute:       0,
         second:       0,
         milliseconds: 0,
      }
   };
   let (mut utc, mut local) = (blank(), blank());
   // SAFETY: both only write the `SYSTEMTIME` they are given, and a null zone
   // means the current one.
   let converted = unsafe {
      FileTimeToSystemTime(&raw const ticks, &raw mut utc) != 0
         && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &raw const utc, &raw mut local) != 0
   };
   converted.then_some(LocalTime {
      year:                local.year,
      month_from_one:      local.month,
      day:                 local.day,
      weekday_from_sunday: local.day_of_week,
      hour:                local.hour,
      minute:              local.minute,
   })
}

#[cfg(unix)]
fn local(at_ms: u64) -> Option<LocalTime> {
   let secs = libc::time_t::try_from(at_ms / 1000).ok()?;
   // SAFETY: `localtime_r` only writes `tm`, and returns null on failure.
   let tm = unsafe {
      let mut tm = std::mem::zeroed::<libc::tm>();
      if libc::localtime_r(&raw const secs, &raw mut tm).is_null() {
         return None;
      }
      tm
   };
   let field = |value: libc::c_int| u16::try_from(value).ok();
   Some(LocalTime {
      year:                field(tm.tm_year + 1900)?,
      month_from_one:      field(tm.tm_mon + 1)?,
      day:                 field(tm.tm_mday)?,
      weekday_from_sunday: field(tm.tm_wday)?,
      hour:                field(tm.tm_hour)?,
      minute:              field(tm.tm_min)?,
   })
}
