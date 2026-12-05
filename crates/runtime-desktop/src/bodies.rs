//! Discord builds a message's body from markup it parsed when the row's view
//! data was made, so its renderer can't draw another string.

pub mod markdown;

use std::{
   cell::Cell,
   ffi::c_void,
   sync::OnceLock,
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   MessageStyle,
   MessageVersion,
};
use phoenix_sigs::locate::{
   header,
   message::{
      self,
      NodeChildren,
   },
};

use self::markdown::{
   Marks,
   Piece,
};
use crate::{
   accessories::argb_to_rgba,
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
const HEADER_ARGS: usize = 20;
/// `Rc<T>` keeps its value after its strong and weak counts.
const RC_VALUE: usize = 2 * size_of::<usize>();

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
type HeaderFn = unsafe extern "C" fn(
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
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
static ROOT: OnceLock<NodeFn> = OnceLock::new();
static CONTEXT_OFFSET: OnceLock<usize> = OnceLock::new();
/// Each header builder's original, by the detour standing in for its calls.
static HEADERS: [OnceLock<HeaderFn>; 3] = [const { OnceLock::new() }; 3];
const HEADER_DETOURS: [HeaderFn; 3] = [header_detour::<0>, header_detour::<1>, header_detour::<2>];
static CHILDREN: OnceLock<NodeChildren> = OnceLock::new();

#[derive(Clone, Copy)]
struct Rendering {
   message_id:        u64,
   default_text_rgba: Option<u32>,
   /// The `(edited)` label's context, null when unknown.
   context:           *const c_void,
}

/// The body builder's root and the versions column put first in it, until a
/// header made while building moves the column under itself.
#[derive(Clone, Copy)]
struct Built {
   message_id: u64,
   root:       *mut c_void,
   column:     *mut c_void,
   moved:      bool,
}

thread_local! {
   static RENDERING: Cell<Option<Rendering>> = const { Cell::new(None) };
   static BUILT: Cell<Option<Built>> = const { Cell::new(None) };
}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let (nodes, root, context_offset) = match locate(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("desktop bodies: {err}, drawing no earlier versions");
         return;
      },
   };
   if NODES.set(nodes).is_err() {
      return;
   }
   let _ = CONTEXT_OFFSET.set(context_offset);
   // SAFETY: runs from `prepare` before Discord's threads reach the builder;
   // the site calls `flex_col(node) -> node`, which the locator checked reads
   // no stack argument.
   let flex_col = unsafe {
      crate::hook_call::<NodeFn>(image, root, root_detour as *const () as usize, "desktop bodies")
   };
   if let Some(flex_col) = flex_col {
      let _ = ROOT.set(flex_col);
      log::info!("desktop bodies: earlier versions drawn first in the root made @ {root:#x}");
      #[cfg(x86_desktop)]
      if let Some(nodes) = NODES.get() {
         crate::history_label::install(image, ix, nodes.edited_label as usize);
      }
   }
   let (calls, children) = match locate_header(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("desktop bodies: {err}, drawing earlier versions above headers");
         return;
      },
   };
   let _ = CHILDREN.set(children);
   let mut builders = Vec::new();
   for call in calls {
      if call.arity.is_some_and(|arity| arity > HEADER_ARGS) {
         log::warn!(
            "desktop bodies: header builder {:#x} reads {:?} arguments",
            call.builder,
            call.arity
         );
         continue;
      }
      if !builders.contains(&call.builder) {
         builders.push(call.builder);
      }
      let slot = builders.iter().position(|&builder| builder == call.builder);
      let Some((slot, detour)) = slot.and_then(|at| Some((at, HEADER_DETOURS.get(at)?))) else {
         log::warn!("desktop bodies: more header builders than detours, skipping {:#x}", call.site);
         continue;
      };
      // SAFETY: as above; the site calls a header builder, whose arguments the
      // locator counted and the detour forwards.
      let header = unsafe {
         crate::hook_call::<HeaderFn>(
            image,
            call.site,
            *detour as *const () as usize,
            "desktop bodies",
         )
      };
      if let Some(header) = header {
         let _ = HEADERS[slot].set(header);
         log::info!(
            "desktop bodies: earlier versions drawn under the header made @ {:#x}",
            call.site
         );
      }
   }
}

fn locate_header(
   ix: &crate::located::LazyIndex<'_>,
) -> Result<(Vec<message::HeaderCall>, NodeChildren), String> {
   let header = crate::located::get("header::message_header", || header::message_header(ix))?;
   let builders = header
      .sites
      .iter()
      .map(|site| site.builder)
      .collect::<Vec<_>>();
   let calls = crate::located::get("message::header_calls", || {
      message::header_calls(ix, &builders)
   })?;
   let children = crate::located::get("message::node_children", || {
      message::node_children(ix, header.child_node)
   })?;
   Ok((calls, children))
}

fn locate(ix: &crate::located::LazyIndex<'_>) -> Result<(Nodes, usize, usize), String> {
   let row = crate::located::MESSAGE_ROW.get(ix)?;
   let body = crate::located::get("message::message_body", || {
      message::message_body(ix, row.func)
   })?;
   let found = crate::located::get("message::body_nodes", || message::body_nodes(ix, &body))?;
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
   Ok((nodes, found.root, found.context))
}

/// # Safety
///
/// `config` is null or the body builder's live config.
pub unsafe fn building_with_versions(
   message_id: u64,
   config: *const c_void,
   default_text_rgba: Option<u32>,
   build: impl FnOnce() -> *mut c_void,
) -> *mut c_void {
   let context = match CONTEXT_OFFSET.get() {
      // SAFETY: the config keeps the label's context at the decoded offset.
      Some(&offset) if !config.is_null() => unsafe {
         config.cast::<u8>().add(offset).cast::<*const c_void>().read_unaligned()
      },
      _ => std::ptr::null(),
   };
   crate::message_decoration::trace("body", message_id, || {
      format!("built, context null {}", context.is_null())
   });
   let outer = RENDERING.replace(Some(Rendering {
      message_id,
      default_text_rgba,
      context,
   }));
   let outer_built = BUILT.take();
   let out = build();
   if let Some(built) = BUILT.take().filter(|built| !built.moved) {
      crate::message_decoration::trace("header", built.message_id, || {
         "none made while building, versions first".to_owned()
      });
   }
   RENDERING.set(outer);
   BUILT.set(outer_built);
   out
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn header_detour<const SLOT: usize>(
   a0: usize,
   a1: usize,
   a2: usize,
   a3: usize,
   s0: usize,
   s1: usize,
   s2: usize,
   s3: usize,
   s4: usize,
   s5: usize,
   s6: usize,
   s7: usize,
   s8: usize,
   s9: usize,
   s10: usize,
   s11: usize,
   s12: usize,
   s13: usize,
   s14: usize,
   s15: usize,
) -> *mut c_void {
   let Some(original) = HEADERS[SLOT].get() else {
      return std::ptr::null_mut();
   };
   // SAFETY: the call's own arguments, forwarded verbatim.
   let header = unsafe {
      original(
         a0, a1, a2, a3, s0, s1, s2, s3, s4, s5, s6, s7, s8, s9, s10, s11, s12, s13, s14, s15,
      )
   };
   // SAFETY: runs where Discord made `header`, on its render thread.
   unsafe { versions_under(header) }
}

/// `header` in a column above the versions column, which leaves the root of
/// the body being built.
///
/// # Safety
///
/// `header` is a node Discord just made on its render thread.
unsafe fn versions_under(header: *mut c_void) -> *mut c_void {
   let Some(built) = BUILT.get() else {
      crate::message_decoration::trace("header", 0, || {
         "made outside a body drawing versions".to_owned()
      });
      return header;
   };
   let (Some(nodes), Some(children)) = (NODES.get(), CHILDREN.get()) else {
      return header;
   };
   if built.moved || header.is_null() {
      return header;
   }
   let id = built.message_id;
   // SAFETY: the node calls take and return live handles, consuming what they
   // are given; `built` is the body being built, whose root lives in its
   // builder's frame.
   unsafe {
      let wrapper = (nodes.flex_col)((nodes.flex)((nodes.new)()));
      if wrapper.is_null() {
         crate::message_decoration::trace("header", id, || "no column".to_owned());
         return header;
      }
      if let Err(why) = take_first(built.root, built.column, children) {
         crate::message_decoration::trace("header", id, || format!("versions left first: {why}"));
         return (nodes.child)(wrapper, header);
      }
      BUILT.set(Some(Built {
         moved: true,
         ..built
      }));
      crate::message_decoration::trace("header", id, || {
         "versions moved under the header".to_owned()
      });
      (nodes.child)((nodes.child)(wrapper, header), built.column)
   }
}

/// Takes `column` out of `root`, whose first child it must be, handing the
/// caller its reference.
///
/// # Safety
///
/// `root` is a live node, and `at` is where nodes keep their children.
unsafe fn take_first(
   root: *mut c_void,
   column: *mut c_void,
   at: &NodeChildren,
) -> Result<(), &'static str> {
   // SAFETY: the caller's guarantees.
   let Children { items, len } = unsafe { children(root, at) }?;
   // SAFETY: `children` checked the node is this thread's alone and found
   // its `len` items.
   unsafe {
      let count = len.cast::<usize>().read_unaligned();
      let first = items.add(at.node).cast::<*mut c_void>().read_unaligned();
      if count == 0 || first != column {
         return Err("the versions are not first");
      }
      std::ptr::copy(items.add(at.item), items, (count - 1) * at.item);
      len.cast::<usize>().write_unaligned(count - 1);
      Ok(())
   }
}

/// # Safety
///
/// `node` is a live node handle.
#[cfg(x86_desktop)]
pub unsafe fn last_child_first(node: *mut c_void) -> Result<(), &'static str> {
   let at = CHILDREN.get().ok_or("node children are not located")?;
   // SAFETY: the caller's guarantee.
   let Children { items, len } = unsafe { children(node, at) }?;
   // SAFETY: `children` checked the node is this thread's alone and found
   // its `len` items.
   unsafe {
      let count = len.cast::<usize>().read_unaligned();
      if count < 2 {
         return Ok(());
      }
      let mut last = vec![0u8; at.item];
      let tail = items.add((count - 1) * at.item);
      std::ptr::copy_nonoverlapping(tail, last.as_mut_ptr(), at.item);
      std::ptr::copy(items, items.add(at.item), (count - 1) * at.item);
      std::ptr::copy_nonoverlapping(last.as_ptr(), items, at.item);
      Ok(())
   }
}

struct Children {
   items: *mut u8,
   len:   *mut u8,
}

/// # Safety
///
/// `node` is a live node, and `at` is where nodes keep their children.
const unsafe fn children(
   node: *mut c_void,
   at: &NodeChildren,
) -> Result<Children, &'static str> {
   // SAFETY: `node` is a live `Rc`, its counts first and its value's children
   // where the locator found them. Discord writes a node in place only while
   // both counts are 1, as callers do.
   unsafe {
      let counts = node.cast::<usize>();
      if counts.read() != 1 || counts.add(1).read() != 1 {
         return Err("the node is shared");
      }
      let value = node.cast::<u8>().add(RC_VALUE);
      let capacity = value.add(at.capacity);
      let inline = capacity.cast::<usize>().read_unaligned() <= (at.capacity - at.data) / at.item;
      Ok(if inline {
         Children {
            items: value.add(at.data),
            len:   capacity,
         }
      } else {
         Children {
            items: value.add(at.data).cast::<*mut u8>().read_unaligned(),
            len:   value.add(at.len),
         }
      })
   }
}

unsafe extern "C" fn root_detour(node: *mut c_void) -> *mut c_void {
   let Some(flex_col) = ROOT.get() else {
      return std::ptr::null_mut();
   };
   // SAFETY: the call's own argument, forwarded.
   let root = unsafe { flex_col(node) };
   let Some(rendering) = RENDERING.take() else {
      crate::message_decoration::trace("root", 0, || "outside the body builder".to_owned());
      return root;
   };
   if root.is_null() {
      return root;
   }
   // SAFETY: runs inside the body builder, which made `root` and holds the
   // context.
   unsafe { versions_first(root, rendering) }
}

#[cfg(x86_desktop)]
pub fn drawing_versions_of() -> Option<u64> {
   BUILT.get().map(|built| built.message_id)
}

pub fn text_tint(message_id: u64) -> Option<u32> {
   crate::message_decoration::of(message_id)
      .filter(|decoration| decoration.style == MessageStyle::DeletedText)
      .map(|_| DELETED_TEXT_ARGB)
}

pub fn row_wash(message_id: u64) -> Option<u32> {
   crate::message_decoration::of(message_id)
      .filter(|decoration| decoration.style == MessageStyle::DeletedOverlay)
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
/// Runs inside the body builder, on Discord's render thread, where `root`
/// was just made and `rendering.context` is the label's context or null.
unsafe fn versions_first(root: *mut c_void, rendering: Rendering) -> *mut c_void {
   let Rendering {
      message_id: id,
      context,
      ..
   } = rendering;
   let Some(nodes) = NODES.get() else {
      crate::message_decoration::trace("versions", id, || "no node calls".to_owned());
      return root;
   };
   let Some(found) = crate::message_decoration::of(id).filter(|found| !found.versions.is_empty())
   else {
      crate::message_decoration::trace("versions", id, || "none to draw".to_owned());
      return root;
   };
   let deleted = found.style == MessageStyle::DeletedText;
   let palette = Palette::of(rendering.default_text_rgba.unwrap_or(FALLBACK_TEXT_RGBA), deleted);
   // SAFETY: the node calls take and return live handles, consuming what they
   // are given.
   unsafe {
      let mut column = (nodes.flex_col)((nodes.flex)((nodes.new)()));
      if column.is_null() {
         crate::message_decoration::trace("versions", id, || "no column".to_owned());
         return root;
      }
      let skip = found.versions.len().saturating_sub(MAX_VERSIONS);
      let mut lines = 0;
      for version in &found.versions[skip..] {
         let line = version_line(nodes, version, &palette, context, deleted);
         if !line.is_null() {
            column = (nodes.child)(column, line);
            lines += 1;
         }
         if column.is_null() {
            crate::message_decoration::trace("versions", id, || "column lost".to_owned());
            return root;
         }
      }
      crate::message_decoration::trace("versions", id, || {
         format!("drew {lines} of {} lines first", found.versions.len() - skip)
      });
      let root = (nodes.child)(root, column);
      BUILT.set(Some(Built {
         message_id: id,
         root,
         column,
         moved: false,
      }));
      root
   }
}

/// # Safety
///
/// As [`versions_first`].
unsafe fn version_line(
   nodes: &Nodes,
   version: &MessageVersion,
   palette: &Palette,
   context: *const c_void,
   deleted: bool,
) -> *mut c_void {
   // SAFETY: as `versions_first`. Texts are `Arc<str>`s on Discord's heap, and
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
/// As [`versions_first`]; `context` is the label's context.
unsafe fn edited_label(
   nodes: &Nodes,
   version: &MessageVersion,
   palette: &Palette,
   context: *const c_void,
   deleted: bool,
) -> *mut c_void {
   let tooltip = local_time(version.edited_at);
   // SAFETY: as `versions_first`; both strings come from Discord's allocator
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

/// The colors, `0xAARRGGBB`, message markdown draws links and code in on a
/// theme whose text is `text_argb`.
pub struct MarkdownColors {
   pub link: u32,
   pub code: u32,
}

impl MarkdownColors {
   pub fn of(text_argb: u32) -> Self {
      if is_dark_theme_text(argb_to_rgba(text_argb)) {
         Self {
            link: LINK_DARK_ARGB,
            code: CODE_DARK_ARGB,
         }
      } else {
         Self {
            link: LINK_LIGHT_ARGB,
            code: CODE_LIGHT_ARGB,
         }
      }
   }
}

/// Styles a word of message markdown marked `marks`, on code blocks colored
/// `code_argb`.
pub fn style_word(s: &gpui::Style, marks: Marks, code_argb: u32) {
   if let Some(weight) = s.at.font_weight.filter(|_| marks.bold) {
      s.float(weight, BOLD_WEIGHT);
   }
   if marks.code {
      s.solid_background(gpui::argb_to_hsla(code_argb));
      s.lengths(&s.at.corner_radii, gpui::gpui_px(4.0));
      s.pad_xy(3.0, 0.0);
      s.shared_string(s.at.font_family, SharedString::from_static(CODE_FONT));
   }
}

/// # Safety
///
/// As [`versions_first`].
unsafe fn piece_node(nodes: &Nodes, piece: &Piece, palette: &Palette) -> *mut c_void {
   // SAFETY: as `versions_first`.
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
               try_style(nodes, &mut node, |s| style_word(s, *marks, palette.code_argb));
            }
            push_text(nodes, node, text)
         },
      }
   }
}

/// # Safety
///
/// As [`versions_first`].
unsafe fn push_text(nodes: &Nodes, node: *mut c_void, text: &str) -> *mut c_void {
   if node.is_null() {
      return node;
   }
   let mut text = SharedString::from_str(text);
   // SAFETY: as `versions_first`; the text moves into the node.
   unsafe { (nodes.push)(node, &raw mut text) }
}

/// # Safety
///
/// As [`versions_first`]; `node` is a live handle or null.
unsafe fn try_style(nodes: &Nodes, node: &mut *mut c_void, f: impl FnOnce(&gpui::Style)) -> bool {
   if node.is_null() || !gpui::located() {
      return false;
   }
   // SAFETY: as `versions_first`; `style_mut` returns the node's live style.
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
   format!(
      "{}, {} {}, {} at {}",
      DAYS.get(usize::from(time.weekday_from_sunday)).unwrap_or(&""),
      MONTHS
         .get(usize::from(time.month_from_one.saturating_sub(1)))
         .unwrap_or(&""),
      time.day,
      time.year,
      phoenix_runtime::time_of_day(time.hour.into(), time.minute.into()),
   )
}

/// [`phoenix_runtime::time_of_day`] of `at_ms` in the user's time zone.
pub fn time_of_day(at_ms: u64) -> Option<String> {
   local(at_ms).map(|time| phoenix_runtime::time_of_day(time.hour.into(), time.minute.into()))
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
