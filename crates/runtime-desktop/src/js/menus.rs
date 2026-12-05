//! `phoenix.ui.menus` and `phoenix.ui.addContextMenuItem`: plugin items in
//! the message, user, server and role context menus.

use std::sync::atomic::{
   AtomicU64,
   Ordering,
};

use phoenix_runtime::js::{
   Engine,
   checked_icon,
};
use rquickjs::{
   CatchResultExt,
   Ctx,
   Exception,
   Function,
   Object,
   Value,
};

use super::{
   Desktop,
   ui::{
      self,
      DesktopAction,
   },
};
use crate::entity_menus::{
   self,
   Menu,
   Target,
};

/// What a handle in `phoenix.ui.menus` stands for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Handle {
   /// The message menu, whose items are `addMessageAction`'s.
   Message,
   Entity(Menu),
}

/// `phoenix.ui.menus`, shared by every plugin so handles compare by identity,
/// and its handles.
pub struct Handles<'js> {
   menus:   Object<'js>,
   handles: Vec<(Handle, Object<'js>)>,
}

/// Sets `menus` and `addContextMenuItem` on `ui`.
pub fn add<'js>(ctx: &Ctx<'js>, plugin: &str, ui: &Object<'js>) -> rquickjs::Result<()> {
   let Some(menus) = handles(ctx)? else {
      return Ok(());
   };
   ui.set("menus", menus)?;
   let owner = plugin.to_owned();
   ui.set(
      "addContextMenuItem",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_item(&ctx, &owner, &options)
      })?,
   )
}

fn handles<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Option<Object<'js>>> {
   let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
      return Ok(None);
   };
   if let Some(made) = registry.menus.borrow().as_ref() {
      return Ok(Some(made.menus.clone()));
   }
   let freeze = ctx
      .globals()
      .get::<_, Object<'js>>("Object")?
      .get::<_, Function<'js>>("freeze")?;
   let menus = Object::new(ctx.clone())?;
   let kinds = std::iter::once(("message", Handle::Message)).chain(
      entity_menus::available().map(|menu| (menu.key(), Handle::Entity(menu))),
   );
   let mut handles = Vec::new();
   for (key, kind) in kinds {
      let handle = Object::new(ctx.clone())?;
      let label = format!("menus.{key}");
      handle.set("toString", Function::new(ctx.clone(), move || label.clone())?)?;
      let handle = freeze.call::<_, Object<'js>>((handle,))?;
      menus.set(key, handle.clone())?;
      handles.push((kind, handle));
   }
   let menus = freeze.call::<_, Object<'js>>((menus,))?;
   *registry.menus.borrow_mut() = Some(Handles {
      menus: menus.clone(),
      handles,
   });
   Ok(Some(menus))
}

fn add_item<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT: AtomicU64 = AtomicU64::new(1);

   let handle = options.get::<_, Value<'js>>("menu")?;
   let registry = ctx
      .userdata::<Desktop<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   let kind = registry
      .menus
      .borrow()
      .as_ref()
      .and_then(|made| {
         made
            .handles
            .iter()
            .find(|(_, known)| known.as_value() == &handle)
            .map(|(kind, _)| *kind)
      })
      .ok_or_else(|| Exception::throw_type(ctx, "expected a menu from phoenix.ui.menus"))?;
   let menu = match kind {
      Handle::Message => return ui::add_message_action(ctx, plugin, options),
      Handle::Entity(menu) => menu,
   };
   let id = NEXT.fetch_add(1, Ordering::Relaxed);
   let item = DesktopAction {
      id,
      plugin: plugin.to_owned(),
      label: options.get("label")?,
      icon: checked_icon(ctx, plugin, options.get("icon")?)?,
      danger: options.get::<_, Option<bool>>("danger")?.unwrap_or(false),
      priority: options.get::<_, Option<i32>>("priority")?.unwrap_or(0),
      visible: options.get("visible")?,
      on_press: options.get("onPress")?,
      parent: None,
   };
   let mut items = registry.menu_items.borrow_mut();
   items.push((menu, item));
   sync(&items);
   drop(items);
   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut items = registry.menu_items.borrow_mut();
         items.retain(|(_, item)| item.id != id);
         sync(&items);
      }
   })?;
   remove.set("update", Function::new(ctx.clone(), || {})?)?;
   Ok(remove)
}

fn sync(items: &[(Menu, DesktopAction<'_>)]) {
   entity_menus::sync(
      items
         .iter()
         .map(|(menu, item)| (*menu, item.meta()))
         .collect(),
   );
}

/// Drops the items `name` added.
pub fn unload(registry: &Desktop<'_>, name: &str) {
   let mut items = registry.menu_items.borrow_mut();
   let before = items.len();
   items.retain(|(_, item)| item.plugin != name);
   if items.len() != before {
      sync(&items);
   }
}

fn context<'js>(ctx: &Ctx<'js>, target: Target) -> rquickjs::Result<Object<'js>> {
   let id = |id: u64| {
      rquickjs::String::from_str(ctx.clone(), &id.to_string()).map(rquickjs::String::into_value)
   };
   let arg = Object::new(ctx.clone())?;
   match target {
      Target::User { user, guild } => {
         arg.set("userId", id(user)?)?;
         let guild = match guild {
            Some(guild) => id(guild)?,
            None => Value::new_null(ctx.clone()),
         };
         arg.set("guildId", guild)?;
      },
      Target::Guild { guild } => arg.set("guildId", id(guild)?)?,
      Target::Role { role } => arg.set("roleId", id(role)?)?,
   }
   Ok(arg)
}

fn callback<'js>(
   ctx: &Ctx<'js>,
   item: u64,
   which: fn(&DesktopAction<'js>) -> Option<Function<'js>>,
) -> Option<(String, Function<'js>)> {
   let registry = ctx.userdata::<Desktop<'js>>()?;
   let items = registry.menu_items.borrow();
   let (_, found) = items.iter().find(|(_, entry)| entry.id == item)?;
   Some((found.plugin.clone(), which(found)?))
}

/// Runs an item's synchronous `visible(ctx)`. A promise counts as `true`.
pub fn visible(engine: &Engine, item: u64, target: Target) -> bool {
   engine.with(|ctx| {
      let Some((plugin, visible)) = callback(&ctx, item, |entry| entry.visible.clone()) else {
         return true;
      };
      let Ok(arg) = context(&ctx, target) else {
         return true;
      };
      match visible.call::<_, Value<'_>>((arg,)).catch(&ctx) {
         Ok(value) if value.is_promise() => true,
         Ok(value) => value.as_bool().unwrap_or(true),
         Err(err) => {
            log::error!("[{plugin}] addContextMenuItem visible: {err}");
            false
         },
      }
   })
}

/// Runs an item's `onPress(ctx)`.
pub fn press(engine: &Engine, item: u64, target: Target) {
   engine.with(|ctx| {
      let Some((plugin, on_press)) = callback(&ctx, item, |entry| Some(entry.on_press.clone()))
      else {
         return;
      };
      let Ok(arg) = context(&ctx, target) else {
         return;
      };
      if let Err(err) = on_press.call::<_, Value<'_>>((arg,)).catch(&ctx) {
         log::error!("[{plugin}] addContextMenuItem onPress: {err}");
      }
   });
}
