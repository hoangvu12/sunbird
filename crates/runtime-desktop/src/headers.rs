//! Plugin icons and text after the author's name in message headers
//! (`phoenix.ui.addMessageHeaderDecoration`) on Desktop Phoenix.
//!
//! Headers are Discord's own `Rc<Node>` trees, not GPUI elements. Each display
//! mode's header row adds the name wrapper with one `child_node` call, found by
//! [`desktop::message_header`]; those calls are pointed at [`name_detour`],
//! which adds the decorations' icons as Discord's node SVG leaves right after,
//! and their text as nodes of their own holding a text child
//! ([`desktop::node_text`]), styled through the node's `StyleRefinement`.
//!
//! The header only knows the message id, so a worker looks its author,
//! channel and guild up in Phoenix's store once per message.

use std::{
   collections::HashMap,
   ffi::c_void,
   sync::{
      LazyLock,
      Mutex,
      OnceLock,
      RwLock,
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::desktop;

use crate::{
   accessories::{
      self,
      Span,
      invalidate_discord_windows,
   },
   gpui,
   members::{
      HEADERS,
      MIN_SNOWFLAKE,
      Target,
   },
};

/// `child_node(node, child) -> node`, `Rc<Node>` handles in and out.
type ChildNodeFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
/// `svg_new(out, path ptr, path len, size)`, writing a node SVG leaf.
type SvgNewFn = unsafe extern "C" fn(*mut u8, *const u8, usize, f32) -> *mut u8;
/// `push_svg(node, &leaf) -> node`, moving the leaf into a child.
type PushSvgFn = unsafe extern "C" fn(*mut c_void, *mut u8) -> *mut c_void;
/// `node_new() -> node`.
type NodeNewFn = unsafe extern "C" fn() -> *mut c_void;
/// `node_style(&mut node) -> &mut StyleRefinement`.
type NodeStyleFn = unsafe extern "C" fn(*mut *mut c_void) -> *mut u8;
/// `push_text(node, &text) -> node`, moving the `SharedString` into a child.
type PushTextFn = unsafe extern "C" fn(*mut c_void, *mut gpui::SharedString) -> *mut c_void;

/// Room for the leaf, which is 0x38 bytes on builds so far; a larger one turns
/// the feature off.
const LEAF_WORDS: usize = 32;
/// The box each header icon gets, in px. Plugins place the shape inside it
/// with their SVG's viewBox.
const ICON_SIZE: f32 = 24.0;
/// The space between two decorations, Discord's 4 px header spacing step. The
/// name keeps its own space before the first.
const ITEM_GAP: f32 = 4.0;
/// One detour per header builder.
const SITES: usize = desktop::MAX_HEADER_BUILDERS;

pub struct Symbols {
   child_node: ChildNodeFn,
   svg_new:    SvgNewFn,
   push_svg:   PushSvgFn,
   svg_color:  usize,
   /// `[frame+slot]` holds the message id at each site.
   slots:      Vec<usize>,
   /// Without it, decorations draw only their icons.
   text:       Option<TextSymbols>,
}

struct TextSymbols {
   node_new:    NodeNewFn,
   node_style:  NodeStyleFn,
   push_text:   PushTextFn,
   font_weight: Option<usize>,
}

static SYMBOLS: OnceLock<Symbols> = OnceLock::new();

/// Hooks the header builders' name calls, from `DllMain`.
pub fn install(image: &Image<'static>, found: Result<Located, String>) {
   let (symbols, sites, frame) = match found {
      Ok(found) => found,
      Err(err) => {
         log::warn!("desktop headers: {err}, skipping");
         return;
      },
   };
   let detours: [usize; SITES] = [
      name_detour::<0> as *const () as usize,
      name_detour::<1> as *const () as usize,
      name_detour::<2> as *const () as usize,
   ];
   let child_node = symbols.child_node as usize;
   if SYMBOLS.set(symbols).is_err() {
      return;
   }
   let frame = frame.island(phoenix_hook::x86::Abi::of(image).arg(2));
   for (site, detour) in sites.into_iter().zip(detours) {
      // SAFETY: runs from `prepare` before Discord threads execute; the island
      // only sets the third argument register, which the two-argument
      // `child_node` does not read, and the detour calls `child_node` itself,
      // stored above.
      match unsafe { image.hook_call(site, &frame, detour) } {
         Ok(target) if target == child_node => {
            log::info!("desktop headers: hooked the header name @ {site:#x}");
         },
         Ok(target) => log::warn!("desktop headers: {site:#x} called {target:#x}"),
         Err(err) => log::warn!("desktop headers: header name hook failed: {err}"),
      }
   }
}

/// The symbols, the call adding the name in each header builder, and what the
/// detours read the message id from.
type Located = (Symbols, Vec<usize>, desktop::Frame);

/// Finds [`Located`]. Runs before any hook goes in.
pub fn locate(image: &Image<'static>) -> Result<Located, String> {
   let row = desktop::message_row(image)?;
   let body = desktop::message_body(image, row.func)?;
   let header = desktop::message_header(image, body.func)?;
   if header.sites.len() > SITES {
      return Err(format!("{} header name calls", header.sites.len()));
   }
   let svg = header.svg;
   if svg.size > LEAF_WORDS * 8 {
      return Err(format!("the node SVG leaf is {:#x} bytes", svg.size));
   }
   let text = gpui::locate(image)
      .then(gpui::layout)
      .flatten()
      .ok_or_else(|| "no GPUI layout".to_owned())
      .and_then(|layout| {
         crate::WINDOWS_CODE
            .then_some(layout)
            .ok_or_else(|| "header text is only located on Windows".to_owned())
      })
      .and_then(|layout| {
         if crate::switches::off(crate::switches::Group::HeaderText) {
            Err("SUNBIRD_DISABLE left out header-text".to_owned())
         } else {
            Ok(layout)
         }
      })
      .and_then(|layout| Ok((desktop::node_text(image, &header, &layout.style)?, layout)));
   let node_text = match text {
      Ok((text, layout)) => {
         // SAFETY: decoded from Discord's own calls: no arguments; the
         // handle's address; the handle and the text's address.
         Some(unsafe {
            TextSymbols {
               node_new:    std::mem::transmute::<usize, NodeNewFn>(text.new),
               node_style:  std::mem::transmute::<usize, NodeStyleFn>(text.style),
               push_text:   std::mem::transmute::<usize, PushTextFn>(text.push),
               font_weight: layout.style.font_weight,
            }
         })
      },
      Err(err) => {
         log::warn!("desktop headers: {err}, header decorations draw only icons");
         None
      },
   };
   // SAFETY: decoded from Discord's own calls with these signatures: two
   // handles; `out`, path and the float size; the handle and the leaf's
   // address.
   let symbols = unsafe {
      Symbols {
         child_node: std::mem::transmute::<usize, ChildNodeFn>(header.child_node),
         svg_new:    std::mem::transmute::<usize, SvgNewFn>(svg.new),
         push_svg:   std::mem::transmute::<usize, PushSvgFn>(svg.push),
         svg_color:  svg.color,
         slots:      header.sites.iter().map(|site| site.slot).collect(),
         text:       node_text,
      }
   };
   let sites = header.sites.iter().map(|site| site.site).collect();
   Ok((symbols, sites, header.frame))
}

/// Message id to its author, channel and guild, `None` while the lookup is
/// pending or when it found nothing.
static AUTHORS: LazyLock<RwLock<HashMap<u64, Option<Target>>>> =
   LazyLock::new(|| RwLock::new(HashMap::new()));
static RESOLVER: OnceLock<mpsc::Sender<u64>> = OnceLock::new();
const MAX_AUTHORS: usize = 8192;

/// Who sent `message_id` and where, queueing the store lookup when unknown.
fn author_of(message_id: u64) -> Option<Target> {
   if let Some(&target) = AUTHORS.read().ok()?.get(&message_id) {
      return target;
   }
   let queue = AUTHORS.write().is_ok_and(|mut map| {
      if map.len() > MAX_AUTHORS {
         map.clear();
      }
      map.insert(message_id, None).is_none()
   });
   if queue {
      let _ = resolver().send(message_id);
   }
   None
}

fn resolver() -> &'static mpsc::Sender<u64> {
   RESOLVER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-authors".to_owned())
         .spawn(move || {
            while let Ok(message_id) = rx.recv() {
               let Some(target) = crate::js::ui::cached_author(message_id) else {
                  continue;
               };
               if let Ok(mut map) = AUTHORS.write() {
                  map.insert(message_id, Some(target));
               }
               // Queues the decorations, or redraws with ones already known.
               if HEADERS.lookup(target).is_some() {
                  invalidate_discord_windows();
               }
            }
         });
      tx
   })
}

/// One thing a header decoration draws.
enum Draw {
   Icon(&'static str, Option<u32>),
   Text(Span),
   /// The space before a decoration that follows another.
   Gap,
}

/// One header draw, logged each time it changes for a message so a live run
/// shows where a decoration stops: the author lookup, the plugin render, or
/// the nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Trace {
   site:    usize,
   author:  Option<Target>,
   /// Decorations drawn for the author, `None` while pending or empty.
   items:   Option<usize>,
   icons:   usize,
   spans:   usize,
   /// Whether a push returned no node, which ends the draw.
   dropped: bool,
}

static TRACES: LazyLock<Mutex<HashMap<u64, Trace>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// Messages traced before tracing stops, which a channel's worth covers.
const MAX_TRACED: usize = 64;

fn trace(message_id: u64, trace: Trace) {
   let Ok(mut traces) = TRACES.lock() else {
      return;
   };
   if traces.get(&message_id) == Some(&trace)
      || (traces.len() >= MAX_TRACED && !traces.contains_key(&message_id))
   {
      return;
   }
   traces.insert(message_id, trace);
   drop(traces);
   log::info!("desktop headers: message {message_id} {trace:?}");
}

/// The message id at `frame`, and what the header decorations drew for its
/// author, queueing what is unknown. Each decoration draws its icons, then
/// its spans; its plain `text` only when it has neither, where icons stand in
/// for text. Decorations after the first start with a [`Draw::Gap`].
fn drawn(symbols: &Symbols, site: usize, frame: *const u8) -> Option<(u64, Trace, Vec<Draw>)> {
   let &slot = symbols.slots.get(site)?;
   // SAFETY: the builder keeps the message id at `[frame+slot]` at the call.
   let message_id = unsafe { frame.add(slot).cast::<u64>().read_unaligned() };
   if message_id < MIN_SNOWFLAKE {
      return None;
   }
   let text = symbols.text.is_some();
   let author = author_of(message_id);
   let items = author.and_then(|target| HEADERS.lookup(target));
   let mut trace = Trace {
      site,
      author,
      items: items.as_ref().map(Vec::len),
      icons: 0,
      spans: 0,
      dropped: false,
   };
   let mut draws = Vec::new();
   for item in items.unwrap_or_default() {
      let parts = {
         let mut spans = item.spans;
         if spans.is_empty() && item.icons.is_empty() && !item.text.is_empty() {
            spans.push(Span {
               text:   item.text,
               color:  item.color,
               weight: None,
            });
         }
         let spans = if text { spans } else { Vec::new() };
         item
            .icons
            .into_iter()
            .map(|(path, color)| Draw::Icon(path, color))
            .chain(spans.into_iter().map(Draw::Text))
            .collect::<Vec<_>>()
      };
      if parts.is_empty() {
         continue;
      }
      if !draws.is_empty() {
         draws.push(Draw::Gap);
      }
      draws.extend(parts);
   }
   let count = |kind: fn(&Draw) -> bool| draws.iter().filter(|draw| kind(draw)).count();
   trace.icons = count(|draw| matches!(draw, Draw::Icon(..)));
   trace.spans = count(|draw| matches!(draw, Draw::Text(..)));
   Some((message_id, trace, draws))
}

/// Adds the SVG leaf of `path` to `node`, returning its handle.
fn push_icon(symbols: &Symbols, node: *mut c_void, path: &str, color: Option<u32>) -> *mut c_void {
   let mut leaf = [0u64; LEAF_WORDS];
   let leaf = leaf.as_mut_ptr().cast::<u8>();
   // SAFETY: `leaf` has room for the node SVG leaf; Discord copies `path` into
   // its own string, and `push_svg` moves the leaf into the node and returns
   // the node's handle, which may be a fresh clone.
   unsafe {
      (symbols.svg_new)(leaf, path.as_ptr(), path.len(), ICON_SIZE);
      if let Some(argb) = color {
         leaf.add(symbols.svg_color).cast::<u32>().write_unaligned(1);
         leaf
            .add(symbols.svg_color + 4)
            .cast::<u32>()
            .write_unaligned(accessories::argb_to_rgba(argb));
      }
      (symbols.push_svg)(node, leaf)
   }
}

/// Adds `span` to `node` as a node of its own holding the text, returning
/// `node`'s handle. Its font comes from the header row.
fn push_span(symbols: &Symbols, text: &TextSymbols, node: *mut c_void, span: &Span) -> *mut c_void {
   // SAFETY: `node_new` takes nothing and returns a fresh handle.
   let mut leaf = unsafe { (text.node_new)() };
   if leaf.is_null() {
      return node;
   }
   // SAFETY: `leaf` is the only handle to its node, so the accessor returns
   // that node's own `StyleRefinement`, which outlives these writes.
   let style = gpui::Style::from_raw(unsafe { (text.node_style)(&raw mut leaf) });
   if let Some(style) = style {
      style.float(style.at.flex_shrink, 0.0);
      if let Some(argb) = span.color {
         style.hsla(style.at.text_color, gpui::argb_to_hsla(argb));
      }
      if let (Some(weight), Some(field)) = (span.weight, text.font_weight) {
         style.float(field, f32::from(weight));
      }
   }
   let mut string = gpui::SharedString::from_str(&span.text);
   // SAFETY: `push_text` moves the `SharedString`, on Discord's heap or
   // static, into the node, and `child_node` moves the node into `node`.
   unsafe {
      leaf = (text.push_text)(leaf, &raw mut string);
      if leaf.is_null() {
         return node;
      }
      (symbols.child_node)(node, leaf)
   }
}

/// Adds an empty node [`ITEM_GAP`] wide to `node`, returning `node`'s handle.
fn push_gap(symbols: &Symbols, text: &TextSymbols, node: *mut c_void) -> *mut c_void {
   // SAFETY: `node_new` takes nothing and returns a fresh handle.
   let mut gap = unsafe { (text.node_new)() };
   if gap.is_null() {
      return node;
   }
   // SAFETY: as in `push_span`.
   if let Some(style) = gpui::Style::from_raw(unsafe { (text.node_style)(&raw mut gap) }) {
      style.length(style.at.size[0], gpui::gpui_px(ITEM_GAP));
      style.float(style.at.flex_shrink, 0.0);
   }
   // SAFETY: `child_node` moves the node into `node`.
   unsafe { (symbols.child_node)(node, gap) }
}

/// `child_node` adding the name wrapper, then the decorations' icons and text.
/// The island hands it what the builder's frame slots are addressed from as
/// `frame`.
unsafe extern "C" fn name_detour<const SITE: usize>(
   node: *mut c_void,
   child: *mut c_void,
   frame: *const u8,
) -> *mut c_void {
   let Some(symbols) = SYMBOLS.get() else {
      return node;
   };
   // SAFETY: forwards `child_node`'s own arguments.
   let mut node = unsafe { (symbols.child_node)(node, child) };
   if !HEADERS.active() || node.is_null() || frame.is_null() {
      return node;
   }
   let Ok(Some((message_id, mut seen, draws))) =
      std::panic::catch_unwind(|| drawn(symbols, SITE, frame))
   else {
      return node;
   };
   for draw in draws {
      node = match (&draw, &symbols.text) {
         (Draw::Icon(path, color), _) => push_icon(symbols, node, path, *color),
         (Draw::Text(span), Some(text)) => push_span(symbols, text, node, span),
         (Draw::Gap, Some(text)) => push_gap(symbols, text, node),
         (Draw::Text(_) | Draw::Gap, None) => node,
      };
      if node.is_null() {
         seen.dropped = true;
         break;
      }
   }
   let _ = std::panic::catch_unwind(|| trace(message_id, seen));
   node
}
