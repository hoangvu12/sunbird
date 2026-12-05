use std::{
   collections::{
      HashMap,
      VecDeque,
   },
   ffi::c_void,
   ptr,
   sync::{
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicBool,
         AtomicU64,
         Ordering,
      },
      mpsc,
   },
};

use phoenix_hook::image::Image;

use crate::{
   context_menu::{
      self,
      ActionMeta,
      RawMenuVec,
   },
   gpui::RcFnVtbl,
};

/// A context menu plugin items can join besides the message menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Menu {
   User,
   Guild,
   Role,
}

impl Menu {
   pub const ALL: [Self; 3] = [Self::User, Self::Guild, Self::Role];

   /// The key of its handle in `phoenix.ui.menus`.
   pub const fn key(self) -> &'static str {
      match self {
         Self::User => "user",
         Self::Guild => "guild",
         Self::Role => "role",
      }
   }

   const fn index(self) -> usize {
      self as usize
   }
}

/// What a menu was opened on, read from its builder's arguments.
#[derive(Clone, Copy, Debug)]
pub enum Target {
   User { user: u64, guild: Option<u64> },
   Guild { guild: u64 },
   Role { role: u64 },
}

impl Target {
   const fn menu(self) -> Menu {
      match self {
         Self::User { .. } => Menu::User,
         Self::Guild { .. } => Menu::Guild,
         Self::Role { .. } => Menu::Role,
      }
   }

   const fn id(self) -> u64 {
      match self {
         Self::User { user: id, .. } | Self::Guild { guild: id } | Self::Role { role: id } => id,
      }
   }
}

const MENUS: usize = Menu::ALL.len();
static HOOKED: [AtomicBool; MENUS] = [const { AtomicBool::new(false) }; MENUS];
static ACTIVE: [AtomicBool; MENUS] = [const { AtomicBool::new(false) }; MENUS];
static ITEMS: RwLock<Vec<(Menu, ActionMeta)>> = RwLock::new(Vec::new());

/// The menus plugin items can join on this build.
pub fn available() -> impl Iterator<Item = Menu> {
   Menu::ALL
      .into_iter()
      .filter(|menu| HOOKED[menu.index()].load(Ordering::Acquire))
}

/// Updates the snapshot of registered items the menu builders read.
pub fn sync(mut items: Vec<(Menu, ActionMeta)>) {
   items.sort_by_key(|(_, item)| (item.priority, item.id));
   for menu in Menu::ALL {
      let any = items.iter().any(|(on, _)| *on == menu);
      ACTIVE[menu.index()].store(any, Ordering::Release);
   }
   if !items.is_empty() {
      press_worker();
   }
   *ITEMS.write().unwrap_or_else(PoisonError::into_inner) = items;
}

type GuildFn = unsafe extern "C" fn(*mut RawMenuVec, u64, usize, usize) -> *mut RawMenuVec;
type RoleFn = unsafe extern "C" fn(*mut RawMenuVec, *const u64, usize, usize) -> *mut RawMenuVec;
type UserFn = unsafe extern "C" fn(
   out: *mut RawMenuVec,
   user: u64,
   guild_tag: usize,
   guild: u64,
   input: *const c_void,
   s1: usize,
   s2: usize,
) -> *mut RawMenuVec;

const GUILD_ARGS: usize = 4;
const ROLE_ARGS: usize = 4;
const USER_ARGS: usize = 7;

static GUILD: OnceLock<GuildFn> = OnceLock::new();
static ROLE: OnceLock<RoleFn> = OnceLock::new();
static USER: OnceLock<UserFn> = OnceLock::new();

/// Locates and hooks the menus from `prepare`, after the message menu, whose
/// item constructors they use.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !context_menu::items_ready() {
      log::warn!("entity menus: no message menu to build items with, skipping");
      return;
   }
   let menus = match crate::located::ENTITY_MENUS.get(ix) {
      Ok(menus) => menus,
      Err(err) => {
         log::warn!("entity menus: {err}, skipping");
         return;
      },
   };
   if menus.guild.args > GUILD_ARGS || menus.role.args > ROLE_ARGS || menus.user.args > USER_ARGS
   {
      log::warn!("entity menus: {menus:x?} take more arguments than the detours, skipping");
      return;
   }
   // SAFETY: runs from `prepare` before Discord's threads; each detour takes
   // its builder's arguments, as checked above.
   unsafe {
      hook(image, Menu::Guild, &GUILD, menus.guild.addr, guild_detour as *const () as usize);
      hook(image, Menu::Role, &ROLE, menus.role.addr, role_detour as *const () as usize);
   }
   let mut calls = 0;
   for &site in &menus.user_calls {
      // SAFETY: as above, and every site calls the user menu builder.
      let original = unsafe {
         crate::hook_call::<UserFn>(image, site, user_detour as *const () as usize, "user menu")
      };
      if let Some(original) = original {
         let _ = USER.set(original);
         calls += 1;
      }
   }
   if calls > 0 {
      HOOKED[Menu::User.index()].store(true, Ordering::Release);
   }
   log::info!(
      "entity menus: hooked {menus:x?}, {calls} of {} user menu calls",
      menus.user_calls.len()
   );
}

/// # Safety
///
/// As [`crate::hook`], with `F` the builder at `target`.
unsafe fn hook<F: Copy>(
   image: &Image<'static>,
   menu: Menu,
   slot: &OnceLock<F>,
   target: usize,
   detour: usize,
) {
   // SAFETY: forwarded from the caller.
   if let Some(original) = unsafe { crate::hook::<F>(image, target, detour, menu.key()) } {
      let _ = slot.set(original);
      HOOKED[menu.index()].store(true, Ordering::Release);
   }
}

unsafe extern "C" fn guild_detour(
   out: *mut RawMenuVec,
   guild: u64,
   a2: usize,
   a3: usize,
) -> *mut RawMenuVec {
   let Some(original) = GUILD.get() else {
      return out;
   };
   // SAFETY: forwards the builder's own arguments.
   let built = unsafe { original(out, guild, a2, a3) };
   add_items(out, Target::Guild { guild });
   built
}

unsafe extern "C" fn role_detour(
   out: *mut RawMenuVec,
   env: *const u64,
   a2: usize,
   a3: usize,
) -> *mut RawMenuVec {
   let Some(original) = ROLE.get() else {
      return out;
   };
   let role = (ACTIVE[Menu::Role.index()].load(Ordering::Acquire) && !env.is_null())
      // SAFETY: the closure's environment is its live `RoleId`.
      .then(|| unsafe { env.read_unaligned() });
   // SAFETY: forwards the builder's own arguments.
   let built = unsafe { original(out, env, a2, a3) };
   if let Some(role) = role {
      add_items(out, Target::Role { role });
   }
   built
}

unsafe extern "C" fn user_detour(
   out: *mut RawMenuVec,
   user: u64,
   guild_tag: usize,
   guild: u64,
   input: *const c_void,
   s1: usize,
   s2: usize,
) -> *mut RawMenuVec {
   let Some(original) = USER.get() else {
      return out;
   };
   // SAFETY: forwards the builder's own arguments.
   let built = unsafe { original(out, user, guild_tag, guild, input, s1, s2) };
   let guild = (guild_tag & 1 == 1 && guild != 0).then_some(guild);
   add_items(out, Target::User { user, guild });
   built
}

fn add_items(out: *mut RawMenuVec, target: Target) {
   let menu = target.menu();
   if out.is_null() || target.id() == 0 || !ACTIVE[menu.index()].load(Ordering::Acquire) {
      return;
   }
   let _ = std::panic::catch_unwind(|| {
      let items = ITEMS.read().unwrap_or_else(PoisonError::into_inner).clone();
      let rows = items
         .into_iter()
         .filter_map(|(on, item)| (on == menu).then_some(item))
         .filter(|item| {
            !item.has_visible
               || phoenix_runtime::engine()
                  .is_none_or(|engine| crate::js::menus::visible(&engine, item.id, target))
         })
         .map(|item| {
            let token = CLICKS
               .lock()
               .unwrap_or_else(PoisonError::into_inner)
               .insert(item.id, target);
            (item, token)
         })
         .collect::<Vec<_>>();
      context_menu::append_rows(out, &rows, &ITEM_VTBL);
   });
}

struct Clicks {
   order: VecDeque<u64>,
   map:   HashMap<u64, (u64, Target)>,
}

impl Clicks {
   /// GPUI rebuilds an open menu every frame, so only recent tokens are kept.
   const MOST: usize = 512;

   fn insert(&mut self, item: u64, target: Target) -> u64 {
      static NEXT: AtomicU64 = AtomicU64::new(1);
      let token = NEXT.fetch_add(1, Ordering::Relaxed);
      while self.order.len() >= Self::MOST {
         if let Some(old) = self.order.pop_front() {
            self.map.remove(&old);
         }
      }
      self.order.push_back(token);
      self.map.insert(token, (item, target));
      token
   }
}

static CLICKS: LazyLock<Mutex<Clicks>> = LazyLock::new(|| {
   Mutex::new(Clicks {
      order: VecDeque::new(),
      map:   HashMap::new(),
   })
});

static ITEM_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: ptr::null(),
   size:          size_of::<u64>(),
   align:         align_of::<u64>(),
   call_once:     item_pressed as *const c_void,
   call_mut:      item_pressed as *const c_void,
   call:          item_pressed as *const c_void,
   extra:         ptr::null(),
};

unsafe extern "C" fn item_pressed(
   data: *const u64,
   _event: *const c_void,
   _window: *mut c_void,
   _app: *mut c_void,
) {
   if data.is_null() {
      return;
   }
   // SAFETY: `data` points to the token `append_rows` stored in the item's `Rc`.
   let token = unsafe { ptr::read_unaligned(data) };
   let click = CLICKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .map
      .get(&token)
      .copied();
   if let Some(click) = click {
      let _ = press_worker().send(click);
   }
}

fn press_worker() -> &'static mpsc::Sender<(u64, Target)> {
   static WORKER: OnceLock<mpsc::Sender<(u64, Target)>> = OnceLock::new();
   WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<(u64, Target)>();
      let _ = std::thread::Builder::new()
         .name("sunbird-menu-item".to_owned())
         .spawn(move || {
            while let Ok((item, target)) = rx.recv() {
               if let Some(engine) = phoenix_runtime::engine() {
                  crate::js::menus::press(&engine, item, target);
               }
            }
         });
      tx
   })
}
