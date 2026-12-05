//! Discord builds a message's body from markup it parsed when the row's view
//! data was made, so its renderer can't draw another string.

use std::{
   ffi::c_void,
   sync::{
      Arc,
      LazyLock,
      OnceLock,
      RwLock,
      mpsc,
   },
};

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
   gpui::SharedString,
};

const DELETED_TEXT_ARGB: u32 = 0xFFF2_3F43;
const DELETED_WASH_ARGB: u32 = 0x26F0_4747;
const EDITED: &str = "(edited)";
const MAX_VERSIONS: usize = 50;
const MAX_CACHE_ENTRIES: usize = 8192;

type NodeNewFn = unsafe extern "C" fn() -> *mut c_void;
type NodeFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type ChildNodeFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
/// Takes the color as `0xRRGGBBAA`.
type TextColorFn = unsafe extern "C" fn(*mut c_void, u32) -> *mut c_void;
/// Moves the text in.
type PushTextFn = unsafe extern "C" fn(*mut c_void, *mut SharedString) -> *mut c_void;
/// Moves both strings in.
type EditedLabelFn = unsafe extern "C" fn(*mut RawVec, *mut RawVec, *const c_void) -> *mut c_void;

struct Nodes {
   new:            NodeNewFn,
   flex:           NodeFn,
   flex_col:       NodeFn,
   child:          ChildNodeFn,
   color:          TextColorFn,
   push:           PushTextFn,
   edited_label:   EditedLabelFn,
   context_offset: usize,
}

static NODES: OnceLock<Nodes> = OnceLock::new();

pub fn install(ix: &crate::located::LazyIndex<'_>) {
   match locate(ix) {
      Ok(nodes) => {
         log::info!(
            "desktop bodies: earlier versions drawn with label {:#x} (context +{:#x})",
            nodes.edited_label as usize,
            nodes.context_offset
         );
         let _ = NODES.set(nodes);
      },
      Err(err) => log::warn!("desktop bodies: {err}, drawing no earlier versions"),
   }
}

fn locate(ix: &crate::located::LazyIndex<'_>) -> Result<Nodes, String> {
   let row = crate::located::MESSAGE_ROW.get(ix)?;
   let body = crate::located::get("message::message_body", || {
      message::message_body(ix, row.func)
   })?;
   let found = crate::located::get("message::body_nodes", || message::body_nodes(ix, &body))?;
   let header = crate::located::get("header::message_header", || header::message_header(ix))?;
   let text = crate::located::get("header::node_text", || header::node_text(ix, &header))?;
   // SAFETY: decoded from Discord's own calls with these signatures: nothing;
   // a handle, twice; two handles; a handle and a packed color; a handle and
   // the text's address; two strings' addresses and the context.
   unsafe {
      Ok(Nodes {
         new:            std::mem::transmute::<usize, NodeNewFn>(text.new),
         flex:           std::mem::transmute::<usize, NodeFn>(found.column[0]),
         flex_col:       std::mem::transmute::<usize, NodeFn>(found.column[1]),
         child:          std::mem::transmute::<usize, ChildNodeFn>(header.child_node),
         color:          std::mem::transmute::<usize, TextColorFn>(text.color),
         push:           std::mem::transmute::<usize, PushTextFn>(text.push),
         edited_label:   std::mem::transmute::<usize, EditedLabelFn>(found.edited_label),
         context_offset: found.context_offset,
      })
   }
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

/// # Safety
///
/// Runs on Discord's render thread right after the body builder returned
/// `body` for `config`, where Discord makes its own nodes.
pub unsafe fn with_versions(
   body: *mut c_void,
   message_id: u64,
   config: *const u8,
   text_rgba: u32,
) -> *mut c_void {
   let Some(nodes) = NODES.get() else {
      return body;
   };
   let Some(found) = body_of(message_id).filter(|found| !found.versions.is_empty()) else {
      return body;
   };
   if body.is_null() || config.is_null() {
      return body;
   }
   let deleted = found.style == BodyStyle::DeletedText;
   let color = dimmed(if deleted { argb_to_rgba(DELETED_TEXT_ARGB) } else { text_rgba });
   // SAFETY: `config` is the builder's live config, which holds the label's
   // context at the decoded offset; the node calls take and return live
   // handles, consuming what they are given.
   unsafe {
      let context = config
         .add(nodes.context_offset)
         .cast::<*const c_void>()
         .read_unaligned();
      let mut column = (nodes.flex_col)((nodes.flex)((nodes.new)()));
      if column.is_null() {
         return body;
      }
      let skip = found.versions.len().saturating_sub(MAX_VERSIONS);
      for version in &found.versions[skip..] {
         let line = version_line(nodes, version, color, context, deleted);
         if !line.is_null() {
            column = (nodes.child)(column, line);
         }
         if column.is_null() {
            return body;
         }
      }
      (nodes.child)(column, body)
   }
}

/// # Safety
///
/// As [`with_versions`]; `context` is the label's context or null.
unsafe fn version_line(
   nodes: &Nodes,
   version: &MessageVersion,
   color: u32,
   context: *const c_void,
   deleted: bool,
) -> *mut c_void {
   // SAFETY: as `with_versions`. The text is an `Arc<str>` on Discord's heap,
   // and the label's strings come from its allocator, all freed by Discord
   // with the nodes they move into.
   unsafe {
      let mut line = (nodes.color)((nodes.new)(), color);
      if line.is_null() {
         return line;
      }
      let mut text = SharedString::from_str(&version.content);
      line = (nodes.push)(line, &raw mut text);
      if line.is_null() || context.is_null() {
         return line;
      }
      let tooltip = local_time(version.edited_at);
      let mut tooltip = host_vec(tooltip.as_ptr(), tooltip.len());
      let mut label_text = host_vec(EDITED.as_ptr(), EDITED.len());
      let mut label = (nodes.edited_label)(&raw mut tooltip, &raw mut label_text, context);
      if deleted && !label.is_null() {
         label = (nodes.color)(label, color);
      }
      if label.is_null() {
         line
      } else {
         (nodes.child)(line, label)
      }
   }
}

fn dimmed(rgba: u32) -> u32 {
   if is_dark_theme_text(rgba) {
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
