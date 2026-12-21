//! Engine API domain: players_chat (Player, Players, StarterPlayer, Teams,
//! the legacy Chat service, TextChatService and its whole TextChat stack,
//! LocalizationService / LocalizationTable / Translator, PlayerViewService).
//! See crates/rustudio-engine/src/domains/mod.rs for the hook contract and
//! checks/parity/players_chat.md for what was measured in Studio.
//!
//! Studio-mode behaviour, where Roblox's backend can't be used for real:
//! - Bans (Players:BanAsync / UnbanAsync) validate their config exactly as
//!   Studio does and then skip the request, printing Studio's "will succeed
//!   on production game servers" line; GetBanHistoryAsync prints its line
//!   and fails as in a test environment. Nothing is ever sent to Roblox.
//! - Groups / friends / user lookups go through the signed-in login session
//!   (players_chat_web.rs), read-only, yielding like Studio.
//! - Chat isn't filtered (Studio has no filter); chat never leaves the
//!   machine: SendAsync crosses from the client runtime to the server one
//!   inside the Play session (play_game.rs) and back.
//! - Legacy DataPersistence (Player:SaveX / LoadX) warns it's deprecated
//!   and keeps nothing, as Studio.
#![allow(unused_imports, unused_variables)]

use std::sync::Mutex;

use mlua::{Function, Lua, MultiValue, Table, Value};
use rbx_dom_weak::types::{Ref, Variant};

use crate::runtime::*;

#[path = "players_chat_web.rs"]
mod web;
#[path = "players_chat_loc.rs"]
pub mod loc;

const LUAU: &str = include_str!("players_chat.luau");
const LUAU_UI: &str = include_str!("players_chat_ui.luau");

pub const METHODS: &[(&str, &str)] = &[
    // Player (Rust: no yield)
    ("AddReplicationFocus", "Player"),
    ("RemoveReplicationFocus", "Player"),
    ("ClearCachedAvatarAppearance", "Player"),
    ("GetCameraState", "Player"),
    ("GetData", "Player"),
    ("GetJoinData", "Player"),
    ("IsVerified", "Player"),
    ("PromptAgeCheck", "Player"),
    ("SetSuperSafeChat", "Player"),
    ("LoadCharacterAppearance", "Player"),
    ("LoadBoolean", "Player"),
    ("LoadNumber", "Player"),
    ("LoadString", "Player"),
    ("LoadInstance", "Player"),
    ("SaveBoolean", "Player"),
    ("SaveNumber", "Player"),
    ("SaveString", "Player"),
    ("SaveInstance", "Player"),
    ("loadBoolean", "Player"),
    ("loadNumber", "Player"),
    ("loadString", "Player"),
    ("loadInstance", "Player"),
    ("saveBoolean", "Player"),
    ("saveNumber", "Player"),
    ("saveString", "Player"),
    ("saveInstance", "Player"),
    ("WaitForDataReady", "Player"),
    ("waitForDataReady", "Player"),
    // Players
    ("GetPlayerFromCharacter", "Players"),
    ("getPlayerFromCharacter", "Players"),
    ("playerFromCharacter", "Players"),
    ("GetUserThumbnailAsync", "Players"),
    ("GetCharacterAppearanceAsync", "Players"),
    ("GetCharacterAppearanceInfoAsync", "Players"),
    ("GetProfileConfigurationFromUserIdAsync", "Players"),
    ("GetHumanoidDescriptionFromUserIdAsync", "Players"),
    ("GetHumanoidDescriptionFromOutfitIdAsync", "Players"),
    ("CreateHumanoidModelFromDescriptionAsync", "Players"),
    ("CreateHumanoidModelFromUserIdAsync", "Players"),
    // Teams
    ("RebalanceTeams", "Teams"),
    // PlayerViewService
    ("GetDeviceCameraCFrame", "PlayerViewService"),
    // LocalizationTable / Translator / LocalizationService (players_chat_loc.rs)
    ("GetContents", "LocalizationTable"),
    ("SetContents", "LocalizationTable"),
    ("GetEntries", "LocalizationTable"),
    ("SetEntries", "LocalizationTable"),
    ("GetString", "LocalizationTable"),
    ("GetTranslator", "LocalizationTable"),
    ("SetEntry", "LocalizationTable"),
    ("SetEntryValue", "LocalizationTable"),
    ("SetEntryKey", "LocalizationTable"),
    ("SetEntrySource", "LocalizationTable"),
    ("SetEntryContext", "LocalizationTable"),
    ("SetEntryExample", "LocalizationTable"),
    ("RemoveEntry", "LocalizationTable"),
    ("RemoveEntryValue", "LocalizationTable"),
    ("RemoveKey", "LocalizationTable"),
    ("RemoveTargetLocale", "LocalizationTable"),
    ("FormatByKey", "Translator"),
    ("Translate", "Translator"),
    ("RobloxOnlyTranslate", "Translator"),
    ("GetTableEntries", "LocalizationService"),
    ("GetCorescriptLocalizations", "LocalizationService"),
    ("GetIsLoadingInternalTranslations", "LocalizationService"),
    ("SetRobloxLocaleId", "LocalizationService"),
    ("IsLoadingInternalTranslationsSettingChanged", "LocalizationService"),
    ("StartTextScraper", "LocalizationService"),
    ("StopTextScraper", "LocalizationService"),
    // Player / Players CoreScript members
    ("GetFriendStatus", "Player"),
    ("HasBlockedPlayer", "Player"),
    ("GetBlockListInitialized", "Player"),
    ("SetBlockListInitialized", "Player"),
    ("AddToBlockList", "Player"),
    ("UpdatePlayerBlocked", "Player"),
    ("RequestFriendship", "Player"),
    ("RevokeFriendship", "Player"),
    ("GetUnder13", "Player"),
    ("GetGlobalUserId", "Player"),
    ("GetCanManageAsync", "Player"),
    ("GetSeatRequested", "Player"),
    ("GetToolRequested", "Player"),
    ("NotifyAgeCheckPassed", "Player"),
    ("SetChatTranslationSettingsLocaleId", "Player"),
    ("SetExperienceSettingsLocaleId", "Player"),
    ("SetHasRobloxSubscription", "Player"),
    ("SetMembershipType", "Player"),
    ("SetModerationAccessKey", "Player"),
    ("Chat", "Players"),
    ("TeamChat", "Players"),
    ("WhisperChat", "Players"),
    ("ReportAbuse", "Players"),
    ("ReportAbuseV3", "Players"),
    ("ReportAvatarAbuse", "Players"),
    ("ReportChatAbuse", "Players"),
    ("SetChatStyle", "Players"),
    ("SetLocalPlayerInfo", "Players"),
    // TextChatService CoreScript members
    ("ChatIsLoaded", "TextChatService"),
    ("GetTextChannelWindows", "TextChatService"),
    ("HasAllocatedUniverseChatContext", "TextChatService"),
    ("IsProtectedChatEnabled", "TextChatService"),
    ("SendEnableChatButtonClicked", "TextChatService"),
    ("SendEnableChatButtonShown", "TextChatService"),
    ("SendExpChatLoadSuccess", "TextChatService"),
    ("SendExpChatMessageClientRendered", "TextChatService"),
    ("SendExpChatWindowScroll", "TextChatService"),
    ("SendExpChatWindowStatusChange", "TextChatService"),
    ("SendTextChatCommandClientSent", "TextChatService"),
    ("setModerationModeEnabled", "TextChatService"),
    ("CanUsersWhisperAsync", "TextChatService"),
    ("GetChatableUserCountAsync", "TextChatService"),
    ("GetPresetsAsync", "TextChatService"),
    ("OnUserChatSettingUpdateAsync", "TextChatService"),
    ("SetAbsolutePosition", "ChannelTabsConfiguration"),
    ("SetAbsoluteSize", "ChannelTabsConfiguration"),
    // Legacy Chat CoreScript members
    ("ChatLocal", "Chat"),
    ("GetShouldUseLuaChat", "Chat"),
    ("ReconcileCommunicationAccess", "Chat"),
    ("RequestModerationModeEnabled", "Chat"),
];

/// Written in Luau (players_chat.luau) because they yield or run callbacks.
pub const LUA_METHODS: &[(&str, &str)] = &[
    ("Kick", "Player"),
    ("LoadCharacter", "Player"),
    ("LoadCharacterAsync", "Player"),
    ("LoadCharacterBlocking", "Player"),
    ("LoadCharacterWithHumanoidDescription", "Player"),
    ("LoadCharacterWithHumanoidDescriptionAsync", "Player"),
    ("LoadCharacterWithAvatarRulesAsync", "Player"),
    ("RequestStreamAroundAsync", "Player"),
    ("IsInGroup", "Player"),
    ("IsInGroupAsync", "Player"),
    ("GetRankInGroup", "Player"),
    ("GetRankInGroupAsync", "Player"),
    ("GetRoleInGroup", "Player"),
    ("GetRoleInGroupAsync", "Player"),
    ("IsFriendsWith", "Player"),
    ("IsFriendsWithAsync", "Player"),
    ("IsBestFriendsWith", "Player"),
    ("GetFriendsOnline", "Player"),
    ("GetFriendsOnlineAsync", "Player"),
    ("GetFriendsInServerAsync", "Player"),
    ("GetFriendsInUniverseAsync", "Player"),
    ("GetFriendsWhoPlayedAsync", "Player"),
    ("GetUserIdFromNameAsync", "Players"),
    ("GetNameFromUserIdAsync", "Players"),
    ("GetFriendsAsync", "Players"),
    ("BanAsync", "Players"),
    ("UnbanAsync", "Players"),
    ("GetBanHistoryAsync", "Players"),
    ("RegisterChatCallback", "Chat"),
    ("InvokeChatCallback", "Chat"),
    ("SetBubbleChatSettings", "Chat"),
    ("CanUserChatAsync", "Chat"),
    ("CanUsersChatAsync", "Chat"),
    ("FilterStringAsync", "Chat"),
    ("FilterStringForBroadcast", "Chat"),
    ("FilterStringForPlayerAsync", "Chat"),
    ("Chat", "Chat"),
    ("CanUserChatAsync", "TextChatService"),
    ("CanUsersChatAsync", "TextChatService"),
    ("CanUsersDirectChatAsync", "TextChatService"),
    ("GetChatGroupsAsync", "TextChatService"),
    ("DisplayBubble", "TextChatService"),
    ("SendAsync", "TextChannel"),
    ("SendInternalAsync", "TextChannel"),
    ("SendDictatedSpeechAsync", "TextChannel"),
    ("SendPresetAsync", "TextChannel"),
    ("DisplaySystemMessage", "TextChannel"),
    ("AddUserAsync", "TextChannel"),
    ("SetDirectChatRequester", "TextChannel"),
    ("DeriveNewMessageProperties", "ChatWindowConfiguration"),
    ("GetTranslatorForPlayerAsync", "LocalizationService"),
    ("GetTranslatorForPlayer", "LocalizationService"),
    ("GetTranslatorForLocaleAsync", "LocalizationService"),
    ("GetCountryRegionForPlayerAsync", "LocalizationService"),
];

pub const EVENTS: &[(&str, &str)] = &[
    ("Chatted", "Chat"),
    ("BubbleChatSettingsChanged", "Chat"),
    ("PlayerChatAvailabilityStatusChanged", "Chat"),
    ("ReconcileCommunicationAccessCompleted", "Chat"),
    ("TimeoutChatAttempt", "Chat"),
    ("SendingMessage", "TextChatService"),
    ("MessageReceived", "TextChatService"),
    ("BubbleDisplayed", "TextChatService"),
    ("MessageReceived", "TextChannel"),
    ("Triggered", "TextChatCommand"),
    // Never fired in a Studio Play test (no membership / subscription
    // changes happen there), as in Studio.
    ("PlayerMembershipChanged", "Players"),
    // (Studio didn't fire it on a respawn in its Play test either.)
    ("EmotesLoaded", "Player"),
    ("UserSubscriptionStatusChanged", "Players"),
    ("AutoTranslateWillRun", "LocalizationService"),
    ("FriendStatusChanged", "Player"),
    ("BlockListChanged", "Player"),
    ("CloudEditSelectionChanged", "Player"),
    ("InstancePinned", "Player"),
    ("InstanceUnpinned", "Player"),
    ("SimulationRadiusChanged", "Player"),
    ("StreamingPinComplete", "Player"),
    ("FriendRequestEvent", "Players"),
    ("PlayerChatted", "Players"),
    ("PlayerConnecting", "Players"),
    ("PlayerDisconnecting", "Players"),
    ("PlayerRejoining", "Players"),
    ("PromptAgeCheckRequested", "Players"),
    // TextChatService CoreScript events
    ("ChatActionReceived", "TextChatService"),
    ("CoreMessageReceived", "TextChatService"),
    ("ExpChatFeatureValueChanged", "TextChatService"),
    ("OnIncomingMessageEvent", "TextChatService"),
    ("SendingUniverseChatMessage", "TextChatService"),
    ("TextChannelWindowAdded", "TextChatService"),
    ("TextChannelWindowRemoved", "TextChatService"),
    ("UniverseChatChannelAllocated", "TextChatService"),
    ("UniverseChatMessageReceived", "TextChatService"),
    ("UserMessageIntentSent", "TextChatService"),
];

/// This VM's first pending Player:Kick message, for play_game.rs to
/// disconnect the player (later ones in the same frame change nothing).
pub fn take_kick(lua: &Lua) -> Option<String> {
    let mut world = lua.app_data_mut::<crate::runtime::World>()?;
    let first = (!world.kicks.is_empty()).then(|| world.kicks.remove(0));
    world.kicks.clear();
    first
}

fn one(v: Value) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![v]))
}

fn none() -> mlua::Result<MultiValue> {
    Ok(MultiValue::new())
}

fn enum_val(lua: &Lua, e: &str, item: &str) -> mlua::Result<Value> {
    let _s = rustudio_core::bench::scope("pc_default_enum");
    // EnumItems are interned per VM. Recompiling and executing a Luau chunk
    // for a default on every property read is unnecessary, particularly for
    // the client's repeated TextChatService.ChatVersion checks.
    match LEnumItem::from_name(e, item) {
        Some(value) => crate::ltypes::enum_value(lua, value),
        // Preserve the original lookup/error behavior for an enum missing from
        // the bundled reflection data rather than inventing a value.
        None => lua.load(format!("return Enum.{e}.{item}")).eval(),
    }
}

fn color(lua: &Lua, r: f32, g: f32, b: f32) -> mlua::Result<Value> {
    variant_to_lua(lua, &Variant::Color3(rbx_dom_weak::types::Color3::new(r, g, b)), None)
}

fn vec2(lua: &Lua, v: [f32; 2]) -> mlua::Result<Value> {
    Ok(Value::UserData(lua.create_userdata(LVector2(glam::Vec2::new(v[0], v[1])))?))
}

fn json_to_lua(lua: &Lua, v: &serde_json::Value) -> mlua::Result<Value> {
    use serde_json::Value as J;
    Ok(match v {
        J::Null => Value::Nil,
        J::Bool(b) => Value::Boolean(*b),
        J::Number(n) => Value::Number(n.as_f64().unwrap_or(0.0)),
        J::String(s) => Value::String(lua.create_string(s)?),
        J::Array(a) => {
            let t = lua.create_table()?;
            for x in a {
                t.raw_push(json_to_lua(lua, x)?)?;
            }
            Value::Table(t)
        }
        J::Object(o) => {
            let t = lua.create_table()?;
            for (k, x) in o {
                t.raw_set(k.as_str(), json_to_lua(lua, x)?)?;
            }
            Value::Table(t)
        }
    })
}

/// A property the domain answers: what's stored, else Studio's default.
fn stored_or(lua: &Lua, r: Ref, key: &str, enum_name: Option<&str>, dflt: impl FnOnce() -> mlua::Result<Value>) -> mlua::Result<Option<Value>> {
    let v = world(lua)?.d().prop(r, key);
    match v {
        Some(v) => Ok(Some(variant_to_lua(lua, &v, enum_name)?)),
        None => dflt().map(Some),
    }
}

/// The value players_chat.luau keeps for a TextChat object (`P[inst][key]`).
fn lua_prop(lua: &Lua, r: Ref, key: &str) -> mlua::Result<Option<Value>> {
    let get: Function = lua.globals().get("__rs_pc_get")?;
    let (found, v): (bool, Value) = get.call((inst_value(lua, r)?, key))?;
    Ok(found.then_some(v))
}

/// Per-VM service lookup watch. A full search is necessary after an
/// unobserved journal reset or a tree edit that may reorder this class.
#[derive(Default)]
struct ChatServiceWatch {
    entries: std::collections::HashMap<String, (u64, Ref, Ref, u64, u64)>,
}

impl ChatServiceWatch {
    fn valid(&mut self, d: &doc::Document, class: &str, r: Ref) -> bool {
        let _scope = rustudio_core::bench::scope("pc_service_validate");
        let root = d.dom.root_ref();
        if !d.dom.get_by_ref(r).is_some_and(|i| i.class.as_str() == class && i.parent() == root) {
            self.entries.remove(class);
            return false;
        }
        let clean = self.entries.get(class).copied().is_some_and(|(id, old_root, old_r, rev, pos)| {
            id == d.id && old_root == root && old_r == r && (rev == d.tree_revision
                || d.marks_since(pos).is_some_and(|marks| marks.iter().all(|mark| match *mark {
                    doc::Mark::Prop(..) => true,
                    doc::Mark::Tree(changed) => changed != root && changed != r
                        && !d.dom.get_by_ref(changed).is_some_and(|i| i.parent() == root && i.class.as_str() == class),
                })))
        });
        let valid = clean || {
            let _scan = rustudio_core::bench::scope("pc_service_rescan");
            d.find_child(root, class) == Some(r)
        };
        if valid {
            let stamp = (d.id, root, r, d.tree_revision, d.journal_end());
            if let Some(entry) = self.entries.get_mut(class) {
                *entry = stamp;
            } else {
                self.entries.insert(class.to_owned(), stamp);
            }
        } else {
            self.entries.remove(class);
        }
        valid
    }
}

/// Per-VM cache stamp for the successful ChatVersion read. It never caches a
/// missing service or a failed read, and a lost journal forces a fresh read.
///
/// What invalidates it, and only that: the service instance is gone or moved,
/// its class or `ChatVersion` changed, or a tree edit could reorder the
/// services under the root. Chat traffic is *not* one of them. A live session's
/// fastest frames spent 10-17 ms of `rt_domains_step` here, because every
/// message's journal marks (and the client's own tree edits, which bumped
/// `revision`) answered "unclean" and made the next frame's `tcs_enabled` walk
/// the whole DataModel again.
#[derive(Default)]
struct ChatVersionWatch {
    stamp: Option<(u64, Ref, Ref, u64)>,
    /// What that read answered, so the cached result alone settles a step.
    cached: bool,
}

impl ChatVersionWatch {
    fn remember_with(&mut self, d: &doc::Document, service: Ref, cached: bool) {
        self.stamp = Some((d.id, d.dom.root_ref(), service, d.journal_end()));
        self.cached = cached;
    }

    fn remember(&mut self, d: &doc::Document, service: Ref) {
        let cached = self.cached;
        self.remember_with(d, service, cached);
    }

    fn valid(&mut self, d: &doc::Document, service: Ref) -> bool {
        let Some((id, old_root, old_service, pos)) = self.stamp else { return false };
        let root = d.dom.root_ref();
        let live = id == d.id && root == old_root && service == old_service
            && d.dom.get_by_ref(service).is_some_and(|i| i.parent() == root && i.class.as_str() == "TextChatService");
        // Only marks that can change which chat system the place runs count.
        // The journal in a live session carries a message or a moving part
        // every frame; treating those as evidence re-walked the DataModel
        // (`tcs_enabled`'s `pc_ensure_ui`) 10-17 ms of every frame, twice.
        // A lost journal (mark_all, or falling off it) is a reset of the very
        // history this stamp was measured against: one fresh read, and the
        // re-stamp below carries the new base, so the next frame is a hit.
        let marks = match d.marks_since(pos) {
            Some(m) => m,
            None => {
                self.stamp = None;
                return false;
            }
        };
        let relevant = marks.iter().any(|mark| match *mark {
            // A write of ChatVersion (a place switching chat systems; a script
            // re-setting it to the same value is rare and not worth a
            // property read to tell apart here).
            doc::Mark::Prop(r, name) => r == service && name.as_str() == "ChatVersion",
            // A tree edit that could reorder the services under the root.
            doc::Mark::Tree(r) => {
                r == root
                    || r == service
                    || d.dom.get_by_ref(r).is_some_and(|i| i.parent() == root && i.class.as_str() == "TextChatService")
            }
        });
        let clean = live && !relevant;
        if clean {
            self.remember(d, service);
        } else {
            self.stamp = None;
        }
        clean
    }

    /// The cached answer, when the stamp still holds: `tcs_enabled`'s step
    /// needs nothing else, so it no longer re-enters Lua to answer what this
    /// already knows (the `pc_ensure_ui` walk of the DataModel happened twice
    /// a frame: once from `tcs_enabled` and once from its cache re-entry).
    fn cached_if_valid(&mut self, d: &doc::Document, service: Ref) -> Option<bool> {
        self.valid(d, service).then_some(self.cached)
    }
}

fn side_name(lua: &Lua) -> mlua::Result<&'static str> {
    let w = world(lua)?;
    Ok(if w.mode == RunMode::Run {
        "Run"
    } else {
        w.side.label()
    })
}

fn deprecated_persistence(lua: &Lua) -> mlua::Result<()> {
    world(lua)?.output.push((
        rustudio_core::log::Level::Warn,
        "DataPersistence is deprecated, please use DataStoreService instead.".into(),
    ));
    Ok(())
}

fn character_of(lua: &Lua, player: Ref) -> mlua::Result<Option<Ref>> {
    Ok(match world(lua)?.d().prop(player, "Character") {
        Some(Variant::Ref(c)) if !c.is_none() => Some(c),
        _ => None,
    })
}

pub fn call(lua: &Lua, name: &str, this: Ref, args: &MultiValue) -> Option<mlua::Result<MultiValue>> {
    if let Some(r) = loc::call(lua, name, this, args) {
        return Some(r);
    }
    if !METHODS.iter().any(|(m, _)| *m == name) {
        return None;
    }
    let class = inst_meta(lua, this).map(|m| m.0).unwrap_or_default();
    if !METHODS.iter().any(|(m, b)| *m == name && rustudio_core::doc::is_a(&class, b)) {
        return None;
    }
    Some(call_inner(lua, name, this, args))
}

fn call_inner(lua: &Lua, name: &str, this: Ref, args: &MultiValue) -> mlua::Result<MultiValue> {
    match name {
        "AddReplicationFocus" | "RemoveReplicationFocus" => {
            let part = opt_inst(&arg(args, 1));
            let is_part = part.is_some_and(|p| {
                world(lua)
                    .ok()
                    .and_then(|w| w.d().class_of(p).map(|c| rustudio_core::doc::is_a(&c, "BasePart")))
                    .unwrap_or(false)
            });
            let streaming = {
                let w = world(lua)?;
                let d = w.d();
                d.workspace().and_then(|ws| d.prop(ws, "StreamingEnabled"))
            };
            if world(lua)?.side == Side::Client && !is_part {
                return Err(rt_err("Invalid replication focus"));
            }
            if !matches!(streaming, Some(Variant::Bool(true))) {
                return Err(rt_err(format!("Workspace.StreamingEnabled is false, cannot {name}")));
            }
            if !is_part {
                return Err(rt_err("Invalid replication focus"));
            }
            // One machine: every part is already streamed in.
            none()
        }
        "ClearCachedAvatarAppearance" | "PromptAgeCheck" => none(),
        "SetSuperSafeChat" => none(),
        "GetCameraState" => Err(rt_err("GetCameraState requires Server Authority to be enabled")),
        "GetData" => Err(rt_err("Player:GetData() is not yet enabled!")),
        // A Play joined without a teleport has no data; after a play-testing
        // teleport: SourcePlaceId, SourceGameId, TeleportData, Members
        // (play_teleport.rs; the session's own World carries it).
        "GetJoinData" => match world(lua)?.teleport_arrival.clone() {
            Some(a) => one(crate::runtime::ext::from_json(lua, &a.join_data())?),
            None => one(Value::Table(lua.create_table()?)),
        },
        "IsVerified" => {
            if world(lua)?.side == Side::Client {
                return Err(rt_err("isVerified() can only be called by the backend server"));
            }
            one(Value::Boolean(false))
        }
        "LoadCharacterAppearance" => {
            // Puts the asset on the character (Accessory / clothing / body
            // colors), as Roblox's appearance loader does.
            let Some(item) = opt_inst(&arg(args, 1)) else {
                return Err(rt_err("Argument 1 missing or nil"));
            };
            if let Some(ch) = character_of(lua, this)? {
                let set: Function = lua.load("return function(i, c) i.Parent = c end").eval()?;
                set.call::<()>((inst_value(lua, item)?, inst_value(lua, ch)?))?;
            }
            none()
        }
        "LoadBoolean" | "loadBoolean" => {
            deprecated_persistence(lua)?;
            one(Value::Boolean(false))
        }
        "LoadNumber" | "loadNumber" => {
            deprecated_persistence(lua)?;
            one(Value::Number(0.0))
        }
        "LoadString" | "loadString" => {
            deprecated_persistence(lua)?;
            one(Value::String(lua.create_string("")?))
        }
        "LoadInstance" | "loadInstance" => {
            deprecated_persistence(lua)?;
            one(Value::Nil)
        }
        "SaveBoolean" | "SaveNumber" | "SaveString" | "SaveInstance" | "saveBoolean" | "saveNumber"
        | "saveString" | "saveInstance" => {
            deprecated_persistence(lua)?;
            none()
        }
        "WaitForDataReady" | "waitForDataReady" => one(Value::Boolean(true)),
        "GetIsLoadingInternalTranslations" | "HasBlockedPlayer" | "GetUnder13" => one(Value::Boolean(false)),
        "GetBlockListInitialized" | "GetCanManageAsync" => one(Value::Boolean(true)),
        "GetFriendStatus" => one(enum_val(lua, "FriendStatus", "NotFriend")?),
        "GetGlobalUserId" => {
            let uid = match world(lua)?.d().prop(this, "UserId") {
                Some(Variant::Int64(n)) => n,
                Some(Variant::Int32(n)) => n as i64,
                _ => 0,
            };
            one(Value::Integer(uid))
        }
        "GetSeatRequested" | "GetToolRequested" => one(Value::Nil),
        "SetRobloxLocaleId"
        | "IsLoadingInternalTranslationsSettingChanged"
        | "StartTextScraper"
        | "StopTextScraper"
        | "SetBlockListInitialized"
        | "AddToBlockList"
        | "UpdatePlayerBlocked"
        | "RequestFriendship"
        | "RevokeFriendship"
        | "NotifyAgeCheckPassed"
        | "SetChatTranslationSettingsLocaleId"
        | "SetExperienceSettingsLocaleId"
        | "SetHasRobloxSubscription"
        | "SetMembershipType"
        | "SetModerationAccessKey"
        | "TeamChat"
        | "WhisperChat"
        | "ReportAbuse"
        | "ReportAbuseV3"
        | "ReportAvatarAbuse"
        | "ReportChatAbuse"
        | "SetChatStyle" => none(),
        "Chat" => none(),
        "SetLocalPlayerInfo" => {
            // Players:SetLocalPlayerInfo(userId, userName,
            // displayName, membershipType, isUnder13). LuaApp
            // calls it from app-launch-info's setToLocalPlayer;
            // the app world also pre-seeds the fixture player
            // from the signed-in account, so this keeps that
            // LocalPlayer in step with the server's answers
            // instead of dropping them on the floor.
            let user_id = match arg(args, 1) {
                Value::Integer(i) => i,
                Value::Number(n) => n as i64,
                _ => 0,
            };
            let text = |i: usize| match arg(args, i) {
                Value::String(s) => s.to_str().ok().map(|s| s.to_string()),
                _ => None,
            };
            let user_name = text(2);
            let display_name = text(3);
            let membership = match arg(args, 4) {
                Value::UserData(u) => u
                    .borrow::<crate::ltypes::LEnumItem>()
                    .ok()
                    .map(|e| e.value),
                Value::Integer(i) => Some(i as u32),
                Value::Number(n) => Some(n as u32),
                _ => None,
            };
            let lp = {
                let w = world(lua)?;
                let d = w.d();
                match d.prop(this, "LocalPlayer") {
                    Some(Variant::Ref(r)) if r != Ref::none() => Some(r),
                    _ => d
                        .dom
                        .get_by_ref(this)
                        .and_then(|inst| {
                            inst.children()
                                .iter()
                                .copied()
                                .find(|c| d.class_of(*c).as_deref() == Some("Player"))
                        }),
                }
            };
            if let Some(lp) = lp {
                let mut w = world(lua)?;
                if user_id != 0 {
                    w.dm()
                        .set_prop_live(lp, rbx_dom_weak::ustr("UserId"), Variant::Int64(user_id));
                }
                if let Some(n) = user_name.as_deref().filter(|n| !n.is_empty()) {
                    w.dm().rename(lp, n);
                }
                if let Some(dn) = display_name {
                    if !dn.is_empty() {
                        w.dm().set_prop_live(
                            lp,
                            rbx_dom_weak::ustr("DisplayName"),
                            Variant::String(dn),
                        );
                    }
                }
                if let Some(m) = membership {
                    w.dm().set_prop_live(
                        lp,
                        rbx_dom_weak::ustr("MembershipType"),
                        Variant::Enum(rbx_dom_weak::types::Enum::from_u32(m)),
                    );
                }
            }
            none()
        }
        "ChatIsLoaded"
        | "SendEnableChatButtonClicked"
        | "SendEnableChatButtonShown"
        | "SendExpChatLoadSuccess"
        | "SendExpChatMessageClientRendered"
        | "SendExpChatWindowScroll"
        | "SendExpChatWindowStatusChange"
        | "SendTextChatCommandClientSent"
        | "ChatLocal"
        | "ReconcileCommunicationAccess"
        | "RequestModerationModeEnabled" => none(),
        "GetShouldUseLuaChat" => one(Value::Boolean(true)),
        "SetAbsolutePosition" | "SetAbsoluteSize" => {
            let v = opt_ud::<LVector2>(&arg(args, 1)).map(|u| u.0).unwrap_or(glam::Vec2::ZERO);
            let k = if name == "SetAbsolutePosition" { "AbsolutePosition" } else { "AbsoluteSize" };
            if let Ok(f) = lua.globals().get::<Function>("__rs_pc_set_layout") {
                let _ = f.call::<()>(("ChannelTabsConfiguration", k, v.x as f64, v.y as f64));
            }
            none()
        }
        "GetTextChannelWindows" | "GetPresetsAsync" => one(Value::Table(lua.create_table()?)),
        "HasAllocatedUniverseChatContext" | "IsProtectedChatEnabled" | "setModerationModeEnabled" => {
            one(Value::Boolean(false))
        }
        "CanUsersWhisperAsync" | "OnUserChatSettingUpdateAsync" => one(Value::Boolean(true)),
        "GetChatableUserCountAsync" => {
            let n = {
                let w = world(lua)?;
                let d = w.d();
                d.find_child(d.dom.root_ref(), "Players")
                    .and_then(|p| d.dom.get_by_ref(p))
                    .map(|i| i.children().iter().filter(|c| d.class_of(**c).as_deref() == Some("Player")).count())
                    .unwrap_or(1)
            };
            one(Value::Integer(n as i64))
        }
        "GetPlayerFromCharacter" | "getPlayerFromCharacter" | "playerFromCharacter" => {
            let found = opt_inst(&arg(args, 1)).and_then(|ch| {
                let w = world(lua).ok()?;
                let d = w.d();
                let kids = d.dom.get_by_ref(this)?.children().to_vec();
                kids.into_iter().find(|p| {
                    d.class_of(*p).is_some_and(|c| c == "Player")
                        && matches!(d.prop(*p, "Character"), Some(Variant::Ref(c)) if c == ch)
                })
            });
            one(opt_ref_value(lua, found)?)
        }
        "GetUserThumbnailAsync" => {
            let id = match arg(args, 1) {
                Value::Number(n) => n as i64,
                Value::Integer(n) => n,
                _ => return Err(rt_err("Argument 1 missing or nil")),
            };
            let kind = opt_ud::<LEnumItem>(&arg(args, 2)).ok_or_else(|| rt_err("Argument 2 missing or nil"))?;
            let size = opt_ud::<LEnumItem>(&arg(args, 3)).ok_or_else(|| rt_err("Argument 3 missing or nil"))?;
            let t = match kind.name.as_str() {
                "HeadShot" => "AvatarHeadShot",
                "AvatarBust" => "AvatarBust",
                "AvatarThumbnail" => "Avatar",
                other => other,
            };
            let (w, h) = size
                .name
                .strip_prefix("Size")
                .and_then(|s| s.split_once('x'))
                .unwrap_or(("420", "420"));
            // Studio answers with the rbxthumb URL and isReady = false
            // (it never waits for the thumbnail service).
            let url = format!("rbxthumb://type={t}&id={id}&w={w}&h={h}");
            Ok(MultiValue::from_vec(vec![
                Value::String(lua.create_string(url)?),
                Value::Boolean(false),
            ]))
        }
        "GetHumanoidDescriptionFromUserIdAsync"
        | "GetHumanoidDescriptionFromOutfitIdAsync"
        | "CreateHumanoidModelFromDescriptionAsync"
        | "CreateHumanoidModelFromUserIdAsync" => {
            let base = name.trim_end_matches("Async");
            crate::runtime::ext::call(lua, base, this, args).unwrap_or_else(|| Err(rt_err(format!("{name} is not available"))))
        }
        "GetCharacterAppearanceAsync" => {
            // The worn assets as a Model (Roblox's CharacterAppearance), built
            // from the session's own avatar for the signed-in user.
            let m = crate::runtime::ext::create_any(lua, "Model")?;
            one(inst_value(lua, m)?)
        }
        "GetCharacterAppearanceInfoAsync" => {
            let uid = match arg(args, 1) {
                Value::Number(n) => n as i64,
                Value::Integer(n) => n,
                _ => return Err(rt_err("Argument 1 missing or nil")),
            };
            let look = world(lua)?.avatar.clone().filter(|l| l.user_id as i64 == uid);
            let t = lua.create_table()?;
            let assets = lua.create_table()?;
            let bc = lua.create_table()?;
            let scales = lua.create_table()?;
            match look {
                Some(l) => {
                    for (k, c) in [("headColorId", l.colors.head), ("torsoColorId", l.colors.torso), ("leftArmColorId", l.colors.left_arm), ("rightArmColorId", l.colors.right_arm), ("leftLegColorId", l.colors.left_leg), ("rightLegColorId", l.colors.right_leg)] {
                        bc.set(k, nearest_brick(c) as u16 as f64)?;
                    }
                    scales.set("height", l.scales.height)?;
                    scales.set("width", l.scales.width)?;
                    scales.set("depth", l.scales.depth)?;
                    scales.set("head", l.scales.head)?;
                    scales.set("bodyType", l.scales.body_type)?;
                    scales.set("proportion", l.scales.proportion)?;
                    t.set("playerAvatarType", if l.r15 { "R15" } else { "R6" })?;
                }
                None => {
                    t.set("playerAvatarType", "R15")?;
                }
            }
            t.set("assets", assets)?;
            t.set("bodyColors", bc)?;
            t.set("scales", scales)?;
            t.set("emotes", lua.create_table()?)?;
            t.set("defaultShirtApplied", false)?;
            t.set("defaultPantsApplied", false)?;
            one(Value::Table(t))
        }
        "GetProfileConfigurationFromUserIdAsync" => {
            let t = lua.create_table()?;
            one(Value::Table(t))
        }
        "RebalanceTeams" => {
            rebalance_teams(lua, this)?;
            none()
        }
        "GetDeviceCameraCFrame" => {
            if opt_inst(&arg(args, 1)).is_none() {
                return Err(rt_err("No player specified"));
            }
            // No head-tracking device: the identity CFrame, as Studio.
            let cf: Value = lua.load("return CFrame.new()").eval()?;
            one(cf)
        }
        _ => none(),
    }
}

/// Teams:RebalanceTeams: players of AutoAssignable teams spread so the
/// counts differ by at most one.
fn rebalance_teams(lua: &Lua, teams: Ref) -> mlua::Result<()> {
    let f: Function = lua
        .load(
            r#"return function(teams)
    local list = {}
    for _, t in teams:GetChildren() do
        if t:IsA("Team") and t.AutoAssignable then table.insert(list, t) end
    end
    if #list == 0 then return end
    local players = {}
    for _, p in game:GetService("Players"):GetPlayers() do
        if p.Team and table.find(list, p.Team) then table.insert(players, p) end
    end
    for i, p in players do
        local t = list[(i - 1) % #list + 1]
        if p.Team ~= t then p.Team = t end
    end
end"#,
        )
        .eval()?;
    f.call::<()>(inst_value(lua, teams)?)
}

/// Studio's values for the Chat / TextChat objects' plain properties (measured
/// in Studio Edit + Play; the generated stubs answer zeros), used until set.
fn studio_default(lua: &Lua, class: &str, key: &str) -> mlua::Result<Option<Value>> {
    let rgb = |r: f32, g: f32, b: f32| color(lua, r / 255.0, g / 255.0, b / 255.0);
    let builder_med = || -> mlua::Result<Value> {
        lua.load(r#"return Font.new("rbxasset://fonts/families/BuilderSans.json", Enum.FontWeight.Medium)"#).eval()
    };
    let builder_bold = || -> mlua::Result<Value> {
        lua.load(r#"return Font.new("rbxasset://fonts/families/BuilderSans.json", Enum.FontWeight.Bold)"#).eval()
    };
    let gotham_med = || -> mlua::Result<Value> {
        lua.load(r#"return Font.new("rbxasset://fonts/families/GothamSSm.json", Enum.FontWeight.Medium)"#).eval()
    };
    let vec3_zero = || -> mlua::Result<Value> {
        variant_to_lua(lua, &Variant::Vector3(rbx_dom_weak::types::Vector3::new(0.0, 0.0, 0.0)), None)
    };
    let s = |v: &str| Ok(Value::String(lua.create_string(v)?));
    let n = |v: f64| Ok(Value::Number(v));
    let b = |v: bool| Ok(Value::Boolean(v));
    let v: mlua::Result<Value> = match (class, key) {
        // Legacy Chat
        ("Chat", "BubbleChatEnabled") => b(false),
        ("Chat", "LoadDefaultChat") => b(true),
        ("Chat", "IsAutoMigrated") => b(false),
        ("Chat", "ModerationMode") => s(""),
        // Player CoreScript chat defaults (Studio overrides rbx_reflection defaults)
        ("Player", "ChatAvailabilityStatus") => s("AllUsers"),
        ("Player", "ChatMode") => enum_val(lua, "ChatMode", "TextAndMenu"),
        ("Player", "ThirdPartyTextChatRestrictionStatus") => enum_val(lua, "ChatRestrictionStatus", "NotRestricted"),
        ("Player", "UnfilteredChat") => b(false),
        ("Player", "VoiceChatVolume") => n(1.0),
        // TextChatService translation defaults
        ("TextChatService", "ChatTranslationEnabled") => b(true),
        ("TextChatService", "ChatTranslationToggleEnabled") => b(false),
        ("TextChatService", "ChatTranslationFTUXShown") => b(true),
        // BubbleChatConfiguration (measured in Studio)
        ("BubbleChatConfiguration", "AdorneeName") => s("HumanoidRootPart"),
        ("BubbleChatConfiguration", "BackgroundColor3") => rgb(250.0, 250.0, 250.0),
        ("BubbleChatConfiguration", "BackgroundTransparency") => n(0.1),
        ("BubbleChatConfiguration", "BubbleDuration") => n(15.0),
        ("BubbleChatConfiguration", "BubblesSpacing") => n(6.0),
        ("BubbleChatConfiguration", "Enabled") => b(true),
        ("BubbleChatConfiguration", "Font") => enum_val(lua, "Font", "BuilderSansMedium"),
        ("BubbleChatConfiguration", "FontFace") => builder_med(),
        ("BubbleChatConfiguration", "LocalPlayerStudsOffset") => vec3_zero(),
        ("BubbleChatConfiguration", "MaxBubbles") => n(3.0),
        ("BubbleChatConfiguration", "MaxDistance") => n(100.0),
        ("BubbleChatConfiguration", "MinimizeDistance") => n(40.0),
        ("BubbleChatConfiguration", "TailVisible") => b(true),
        ("BubbleChatConfiguration", "TextColor3") => rgb(57.0, 59.0, 61.0),
        ("BubbleChatConfiguration", "TextSize") => n(20.0),
        ("BubbleChatConfiguration", "VerticalStudsOffset") => n(0.0),
        // ChatWindowConfiguration (measured in Studio)
        ("ChatWindowConfiguration", "BackgroundColor3") => rgb(25.0, 27.0, 29.0),
        ("ChatWindowConfiguration", "BackgroundTransparency") => n(0.3),
        ("ChatWindowConfiguration", "Enabled") => b(true),
        ("ChatWindowConfiguration", "FontFace") => builder_med(),
        ("ChatWindowConfiguration", "HeightScale" | "WidthScale") => n(1.0),
        ("ChatWindowConfiguration", "HorizontalAlignment") => enum_val(lua, "HorizontalAlignment", "Left"),
        ("ChatWindowConfiguration", "TextChannelDisplayMode") => enum_val(lua, "TextChannelDisplayMode", "AllTextChannels"),
        ("ChatWindowConfiguration", "TextColor3") => rgb(255.0, 255.0, 255.0),
        ("ChatWindowConfiguration", "TextSize") => n(18.0),
        ("ChatWindowConfiguration", "TextStrokeColor3") => rgb(0.0, 0.0, 0.0),
        ("ChatWindowConfiguration", "TextStrokeTransparency") => n(0.5),
        ("ChatWindowConfiguration", "VerticalAlignment") => enum_val(lua, "VerticalAlignment", "Top"),
        // ChatInputBarConfiguration (measured in Studio)
        ("ChatInputBarConfiguration", "AutocompleteEnabled") => b(true),
        ("ChatInputBarConfiguration", "BackgroundColor3") => rgb(25.0, 27.0, 29.0),
        ("ChatInputBarConfiguration", "BackgroundTransparency") => n(0.2),
        ("ChatInputBarConfiguration", "Enabled") => b(true),
        ("ChatInputBarConfiguration", "FontFace") => builder_med(),
        ("ChatInputBarConfiguration", "KeyboardKeyCode") => enum_val(lua, "KeyCode", "Slash"),
        ("ChatInputBarConfiguration", "PlaceholderColor3") => rgb(178.0, 178.0, 178.0),
        ("ChatInputBarConfiguration", "TextColor3") => rgb(255.0, 255.0, 255.0),
        ("ChatInputBarConfiguration", "TextSize") => n(18.0),
        ("ChatInputBarConfiguration", "TextStrokeColor3") => rgb(0.0, 0.0, 0.0),
        ("ChatInputBarConfiguration", "TextStrokeTransparency") => n(0.5),
        // ChannelTabsConfiguration (measured in Studio)
        ("ChannelTabsConfiguration", "BackgroundColor3") => rgb(25.0, 27.0, 29.0),
        ("ChannelTabsConfiguration", "BackgroundTransparency") => n(0.0),
        ("ChannelTabsConfiguration", "Enabled") => b(false),
        ("ChannelTabsConfiguration", "FontFace") => builder_bold(),
        ("ChannelTabsConfiguration", "HoverBackgroundColor3") => rgb(125.0, 125.0, 125.0),
        ("ChannelTabsConfiguration", "SelectedTabTextColor3") => rgb(255.0, 255.0, 255.0),
        ("ChannelTabsConfiguration", "TextColor3") => rgb(175.0, 175.0, 175.0),
        ("ChannelTabsConfiguration", "TextSize") => n(18.0),
        ("ChannelTabsConfiguration", "TextStrokeColor3") => rgb(0.0, 0.0, 0.0),
        ("ChannelTabsConfiguration", "TextStrokeTransparency") => n(1.0),
        // TextChatCommand / TextSource / TextChannel / TextChatService
        ("TextChatCommand", "Enabled" | "AutocompleteVisible") => b(true),
        ("TextChatCommand", "PrimaryAlias" | "SecondaryAlias") => s(""),
        ("TextSource", "CanSend") => b(true),
        ("TextSource", "UserId") => n(0.0),
        ("TextChannel", "AddPlayersOnJoin") => b(false),
        ("TextChatService", "CreateDefaultCommands" | "CreateDefaultTextChannels") => b(true),
        ("TextChatService", "HasSeenDeprecationDialog" | "IsLegacyChatDisabled") => b(false),
        ("TextChatService", "PlatformIntegratedChat") => enum_val(lua, "RolloutState", "Disabled"),
        ("TextChatService", "ChatVersion") => enum_val(lua, "ChatVersion", "LegacyChatService"),
        // Player CoreScript properties
        ("Player", "AppearanceDidLoad") => b(true),
        ("Player", "Guest" | "Teleported" | "TeleportedIn" | "VREnabled") => b(false),
        ("Player", "OsPlatform" | "PlatformName") => s("Windows"),
        ("Player", "VRDevice") => s(""),
        ("LocalizationService", "ForcePlayModeGameLocaleId" | "ForcePlayModeRobloxLocaleId" | "RobloxForcePlayModeGameLocaleId" | "RobloxForcePlayModeRobloxLocaleId") => s(""),
        ("LocalizationService", "IsTextScraperRunning") => b(false),
        // MessageProperties defaults (measured in Studio)
        ("TextChatMessageProperties" | "BubbleChatMessageProperties" | "ChatWindowMessageProperties", "PrefixText" | "Translation" | "Text") => s(""),
        ("BubbleChatMessageProperties", "BackgroundColor3") => rgb(250.0, 250.0, 250.0),
        ("BubbleChatMessageProperties", "BackgroundTransparency") => n(0.1),
        ("BubbleChatMessageProperties", "FontFace") => gotham_med(),
        ("BubbleChatMessageProperties", "TailVisible") => b(true),
        ("BubbleChatMessageProperties", "TextColor3") => rgb(57.0, 59.0, 61.0),
        ("BubbleChatMessageProperties", "TextSize") => n(16.0),
        ("ChatWindowMessageProperties", "FontFace") => builder_med(),
        ("ChatWindowMessageProperties", "TextColor3") => rgb(255.0, 255.0, 255.0),
        ("ChatWindowMessageProperties", "TextSize") => n(18.0),
        ("ChatWindowMessageProperties", "TextStrokeColor3") => rgb(0.0, 0.0, 0.0),
        ("ChatWindowMessageProperties", "TextStrokeTransparency") => n(0.5),
        _ => return Ok(None),
    };
    v.map(Some)
}

pub fn prop_get(lua: &Lua, r: Ref, class: &str, key: &str) -> mlua::Result<Option<Value>> {
    if let Some(v) = loc::prop_get(lua, r, class, key)? {
        return Ok(Some(v));
    }
    let explicitly_stored = world(lua)?
        .d()
        .dom
        .get_by_ref(r)
        .is_some_and(|i| i.properties.contains_key(&rbx_dom_weak::ustr(key)));
    if !explicitly_stored {
        if let Some(v) = studio_default(lua, class, key)? {
            return Ok(Some(v));
        }
    }
    match (class, key) {
        // Play's local player carries the account's (play.rs create_player);
        // a Player without them reads as Studio's offline answer.
        ("Player", "MembershipType") => stored_or(lua, r, key, Some("MembershipType"), || enum_val(lua, "MembershipType", "None")),
        ("Player", "AccountAge") => stored_or(lua, r, key, None, || Ok(Value::Number(0.0))),
        ("Player", "CharacterAppearanceId") => stored_or(lua, r, key, None, || {
            Ok(match world(lua)?.d().prop(r, "UserId") {
                Some(Variant::Int64(u)) => Value::Number(u as f64),
                _ => Value::Number(0.0),
            })
        }),
        ("Player", "AgeChecked") => stored_or(lua, r, key, Some("AgeCheckStatus"), || enum_val(lua, "AgeCheckStatus", "Unchecked")),
        ("Player", "FrustumStreaming") => stored_or(lua, r, key, Some("FrustumStreamingMode"), || enum_val(lua, "FrustumStreamingMode", "Default")),
        ("Player", "DeviceTrustLevel") => {
            // Hidden; Studio's own build doesn't even list it. The first
            // (unknown) level.
            // Without the enum (an older Studio, like the one measured) the
            // member doesn't exist there either: Studio's error.
            let v: Value = lua
                .load("local ok, e = pcall(function() return Enum.PlayerDeviceTrustLevel end) return ok and e and e:GetEnumItems()[1] or nil")
                .eval()?;
            if v.is_nil() {
                let full = world(lua)?.full_name(r);
                return Err(rt_err(format!("DeviceTrustLevel is not a valid member of Player \"{full}\"")));
            }
            Ok(Some(v))
        }
        // The User value of a Studio test player (tostring as Studio prints it).
        ("Player", "User") => Ok(Some(Value::String(lua.create_string("U1.AQAAAAAAAAAAAAAAAAAAAAA")?))),
        ("Player", "ChatAvailabilityStatus") => stored_or(lua, r, key, None, || Ok(Value::String(lua.create_string("AllUsers")?))),
        ("Player", "ChatMode") => stored_or(lua, r, key, Some("ChatMode"), || enum_val(lua, "ChatMode", "TextAndMenu")),
        ("Player", "ThirdPartyTextChatRestrictionStatus") => stored_or(lua, r, key, Some("ChatRestrictionStatus"), || enum_val(lua, "ChatRestrictionStatus", "NotRestricted")),
        ("Player", "UnfilteredChat") => stored_or(lua, r, key, None, || Ok(Value::Boolean(false))),
        ("Player", "VoiceChatVolume") => stored_or(lua, r, key, None, || Ok(Value::Number(1.0))),
        ("Players", "BubbleChat") => stored_or(lua, r, key, None, || Ok(Value::Boolean(false))),
        ("Players", "ClassicChat") => stored_or(lua, r, key, None, || Ok(Value::Boolean(true))),
        // A local / unpublished place's server size in Studio.
        ("Players", "MaxPlayers") => stored_or(lua, r, key, None, || Ok(Value::Number(12.0))),
        ("Players", "PreferredPlayers") => stored_or(lua, r, key, None, || Ok(Value::Number(0.0))),
        ("StarterPlayer", "LoadCharacterLayeredClothing ") | ("StarterPlayer", "LoadCharacterLayeredClothing") => {
            stored_or(lua, r, "LoadCharacterLayeredClothing", Some("LoadCharacterLayeredClothing"), || {
                enum_val(lua, "LoadCharacterLayeredClothing", "Default")
            })
        }
        ("TextChatService", "ChatTranslationEnabled") => stored_or(lua, r, key, None, || Ok(Value::Boolean(true))),
        ("TextChatService", "ChatTranslationToggleEnabled") => stored_or(lua, r, key, None, || Ok(Value::Boolean(false))),
        ("TextChatService", "ChatTranslationFTUXShown") => stored_or(lua, r, key, None, || Ok(Value::Boolean(true))),
        ("Team", "ChildOrder") => {
            let idx = {
                let w = world(lua)?;
                let d = w.d();
                let stored_i = match d.prop(r, "ChildOrder") {
                    Some(Variant::Int32(n)) => Some(n as i64),
                    Some(Variant::Int64(n)) => Some(n),
                    _ => None,
                };
                if let Some(n) = stored_i {
                    n
                } else {
                    let parent = d.dom.get_by_ref(r).map(|i| i.parent()).unwrap_or(Ref::none());
                    d.dom
                        .get_by_ref(parent)
                        .and_then(|p| {
                            p.children()
                                .iter()
                                .filter(|&&c| d.dom.get_by_ref(c).is_some_and(|i| i.class == "Team"))
                                .position(|&c| c == r)
                        })
                        .unwrap_or(0) as i64
                }
            };
            Ok(Some(Value::Integer(idx)))
        }
        ("TextChannel", "DirectChatRequester") => Ok(Some(lua_prop(lua, r, key)?.unwrap_or(Value::Nil))),
        ("TextChannel", "IsDefaultTextChannel") => {
            let nm = world(lua)?.d().dom.get_by_ref(r).map(|i| i.name.clone()).unwrap_or_default();
            Ok(Some(Value::Boolean(nm == "RBXGeneral" || nm == "RBXSystem" || nm.starts_with("RBXTeam"))))
        }
        ("TextChatMessage", _) => {
            let mapped = match key {
                "PrefixTextInternal" => "PrefixText",
                "TextInternal" | "OriginalText" | "RewrittenText" => "Text",
                "TranslationInternal" | "RewrittenTranslation" => "Translation",
                _ => key,
            };
            if let Some(v) = lua_prop(lua, r, mapped)? {
                return Ok(Some(v));
            }
            let v = match key {
                "MessageId" | "Metadata" | "PrefixText" | "Text" | "Translation"
                | "PrefixTextInternal" | "TextInternal" | "TranslationInternal"
                | "OriginalText" | "RewrittenText" | "RewrittenTranslation"
                | "ChatActionType" | "PresetChatVersion" | "PresetId" => Value::String(lua.create_string("")?),
                "ForModeration" | "IsHiddenMessage" | "IsHistorical" | "WasRewritten" => Value::Boolean(false),
                "Status" => enum_val(lua, "TextChatMessageStatus", "Unknown")?,
                "Timestamp" => lua.load("return DateTime.fromUnixTimestamp(0)").eval()?,
                "TextChannel" | "TextSource" | "BubbleChatMessageProperties" | "ChatWindowMessageProperties" => Value::Nil,
                _ => return Ok(None),
            };
            Ok(Some(v))
        }
        ("TextChatMessageProperties" | "BubbleChatMessageProperties" | "ChatWindowMessageProperties", "PrefixText" | "Translation" | "Text") => {
            stored_or(lua, r, key, None, || Ok(Value::String(lua.create_string("")?)))
        }
        ("ChatWindowMessageProperties", "PrefixTextProperties") => {
            let v = match world(lua)?.d().prop(r, key) {
                Some(Variant::Ref(x)) if !x.is_none() => Some(x),
                _ => None,
            };
            Ok(Some(opt_ref_value(lua, v)?))
        }
        ("ChatInputBarConfiguration" | "ChatWindowConfiguration" | "ChannelTabsConfiguration", "AbsolutePosition" | "AbsoluteSize" | "AbsolutePositionWrite" | "AbsoluteSizeWrite") => {
            if world(lua)?.side != Side::Client {
                return Ok(Some(vec2(lua, [0.0, 0.0])?));
            }
            if class == "ChannelTabsConfiguration" {
                let enabled = match world(lua)?.d().prop(r, "Enabled") {
                    Some(Variant::Bool(b)) => b,
                    _ => false,
                };
                if !enabled {
                    return Ok(Some(vec2(lua, [0.0, 0.0])?));
                }
            }
            let rk = key.trim_end_matches("Write");
            let (x, y): (f32, f32) = lua
                .globals()
                .get::<Function>("__rs_pc_layout")
                .and_then(|f| f.call((class, rk)))
                .unwrap_or((0.0, 0.0));
            Ok(Some(vec2(lua, [x, y])?))
        }
        ("ChatInputBarConfiguration", "IsFocused" | "IsFocusedWrite") => {
            if world(lua)?.side != Side::Client {
                return Ok(Some(Value::Boolean(false)));
            }
            let f: bool = lua
                .globals()
                .get::<Function>("__rs_pc_layout")
                .and_then(|f| f.call((class, "IsFocused")))
                .unwrap_or(false);
            Ok(Some(Value::Boolean(f)))
        }
        // The default chat's TextBox is in CoreGui: scripts get nil unless a custom one was set.
        ("ChatInputBarConfiguration", "TextBox" | "TargetTextChannel") => {
            let v = match world(lua)?.d().prop(r, key) {
                Some(Variant::Ref(x)) if !x.is_none() => Some(x),
                _ => None,
            };
            Ok(Some(opt_ref_value(lua, v)?))
        }
        _ => Ok(None),
    }
}

pub fn newindex(lua: &Lua, r: Ref, class: &str, key: &str, value: &Value) -> mlua::Result<bool> {
    if loc::newindex(lua, r, class, key, value)? {
        return Ok(true);
    }
    match (class, key) {
        ("Player", "Team") => {
            let new_team = match value {
                Value::Nil => Ref::none(),
                v => {
                    let tr = opt_inst(v).ok_or_else(|| {
                        rt_err(format!("Unable to assign property Team. Object expected, got {}", v.type_name()))
                    })?;
                    let is_team = world(lua)?.d().class_of(tr).is_some_and(|c| c == "Team");
                    if !is_team {
                        return Err(rt_err("Unable to assign property Team. Team expected"));
                    }
                    tr
                }
            };
            let (old_team, team_color) = {
                let w = world(lua)?;
                let d = w.d();
                let old = match d.prop(r, "Team") {
                    Some(Variant::Ref(t)) if d.exists(t) => t,
                    _ => Ref::none(),
                };
                let color = if new_team.is_some() {
                    team_brick_color(d, new_team)
                } else {
                    None
                };
                (old, color)
            };
            store_prop(lua, r, "Team", Variant::Ref(new_team))?;
            if new_team.is_some() {
                store_prop(lua, r, "Neutral", Variant::Bool(false))?;
                if let Some(bc) = team_color {
                    store_prop(lua, r, "TeamColor", Variant::BrickColor(bc))?;
                }
            } else {
                store_prop(lua, r, "Neutral", Variant::Bool(true))?;
            }
            fire_team_membership(lua, r, old_team, new_team)?;
            Ok(true)
        }
        ("Player", "TeamColor") => {
            let bc = opt_ud::<crate::ltypes::LBrickColor>(value)
                .ok_or_else(|| {
                    rt_err(format!(
                        "Unable to assign property TeamColor. BrickColor expected, got {}",
                        value.type_name()
                    ))
                })?
                .0;
            let (old_team, neutral, matched) = {
                let w = world(lua)?;
                let d = w.d();
                let old = match d.prop(r, "Team") {
                    Some(Variant::Ref(t)) if d.exists(t) => t,
                    _ => Ref::none(),
                };
                let neutral = matches!(d.prop(r, "Neutral"), Some(Variant::Bool(true)));
                let matched = if neutral {
                    Ref::none()
                } else {
                    find_team_by_color(d, bc).unwrap_or(Ref::none())
                };
                (old, neutral, matched)
            };
            store_prop(lua, r, "TeamColor", Variant::BrickColor(bc))?;
            if !neutral && matched != old_team {
                store_prop(lua, r, "Team", Variant::Ref(matched))?;
                fire_team_membership(lua, r, old_team, matched)?;
            }
            Ok(true)
        }
        ("Player", "Neutral") => {
            let on = !matches!(value, Value::Nil | Value::Boolean(false));
            let (old_team, matched) = {
                let w = world(lua)?;
                let d = w.d();
                let old = match d.prop(r, "Team") {
                    Some(Variant::Ref(t)) if d.exists(t) => t,
                    _ => Ref::none(),
                };
                let matched = if on {
                    Ref::none()
                } else {
                    team_brick_color(d, r)
                        .and_then(|bc| find_team_by_color(d, bc))
                        .unwrap_or(Ref::none())
                };
                (old, matched)
            };
            store_prop(lua, r, "Neutral", Variant::Bool(on))?;
            if matched != old_team {
                store_prop(lua, r, "Team", Variant::Ref(matched))?;
                fire_team_membership(lua, r, old_team, matched)?;
            }
            Ok(true)
        }
        ("TextChannel" | "TextChatService", "OnIncomingMessage")
        | ("TextChannel", "ShouldDeliverCallback")
        | ("TextChatService", "OnBubbleAdded" | "OnChatWindowAdded") => {
            set_callback(lua, r, key, value.clone())?;
            Ok(true)
        }
        ("ChatInputBarConfiguration" | "ChatWindowConfiguration", "AbsolutePositionWrite" | "AbsoluteSizeWrite") => {
            let v = opt_ud::<LVector2>(value).map(|u| u.0).unwrap_or(glam::Vec2::ZERO);
            let k = key.trim_end_matches("Write");
            if let Ok(f) = lua.globals().get::<Function>("__rs_pc_set_layout") {
                let _ = f.call::<()>((class, k, v.x as f64, v.y as f64));
            }
            Ok(true)
        }
        ("ChatInputBarConfiguration", "IsFocusedWrite") => {
            let b = matches!(value, Value::Boolean(true));
            if let Ok(f) = lua.globals().get::<Function>("__rs_pc_set_layout") {
                let _ = f.call::<()>((class, "IsFocused", b, 0.0));
            }
            Ok(true)
        }
        ("TextChannel", "DirectChatRequester")
        | ("TextSource", "UserId")
        | ("ChatInputBarConfiguration", "IsFocused" | "AbsolutePosition" | "AbsoluteSize")
        | ("ChatWindowConfiguration", "AbsolutePosition" | "AbsoluteSize")
        | ("ChannelTabsConfiguration", "AbsolutePosition" | "AbsoluteSize") => {
            Err(rt_err(format!("Unable to assign property {key}. Property is read only")))
        }
        ("BubbleChatConfiguration", "Font") => {
            // Sync legacy Enum.Font writes to FontFace as Studio does.
            if opt_ud::<LEnumItem>(value).is_some() {
                let _ = lua
                    .load("local i, e = ... pcall(function() i.FontFace = Font.fromEnum(e) end)")
                    .call::<()>((inst_value(lua, r)?, value.clone()));
            }
            Ok(false)
        }
        ("TextChatMessage", _) => {
            let set: Function = lua.globals().get("__rs_pc_set")?;
            set.call::<()>((inst_value(lua, r)?, key, value.clone()))?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub fn write_acts(class: &str, key: &str) -> bool {
    matches!(
        (class, key),
        ("Player", "Team" | "TeamColor" | "Neutral")
            | ("TextChannel" | "TextChatService", "OnIncomingMessage")
            | ("TextChannel", "ShouldDeliverCallback")
            | ("TextChatService", "OnBubbleAdded" | "OnChatWindowAdded")
            | ("BubbleChatConfiguration", "Font")
            | ("TextChatMessage", _)
            | ("LocalizationTable", "Root")
            | ("ChatInputBarConfiguration" | "ChatWindowConfiguration", "AbsolutePositionWrite" | "AbsoluteSizeWrite")
            | ("ChatInputBarConfiguration", "IsFocusedWrite")
    )
}

fn team_brick_color(d: &rustudio_core::doc::Document, r: Ref) -> Option<rbx_dom_weak::types::BrickColor> {
    match d.prop(r, "TeamColor") {
        Some(Variant::BrickColor(bc)) => Some(bc),
        Some(Variant::Int32(n)) => rbx_dom_weak::types::BrickColor::from_number(n as u16),
        None => Some(rbx_dom_weak::types::BrickColor::MediumStoneGrey),
        _ => None,
    }
}

fn find_team_by_color(d: &rustudio_core::doc::Document, bc: rbx_dom_weak::types::BrickColor) -> Option<Ref> {
    let teams = d.find_child(d.dom.root_ref(), "Teams")?;
    let inst = d.dom.get_by_ref(teams)?;
    inst.children().iter().copied().find(|c| {
        d.class_of(*c).is_some_and(|k| k == "Team") && team_brick_color(d, *c) == Some(bc)
    })
}

fn fire_team_membership(lua: &Lua, player: Ref, old_team: Ref, new_team: Ref) -> mlua::Result<()> {
    if old_team == new_team {
        return Ok(());
    }
    let pv = inst_value(lua, player)?;
    let mut w = world(lua)?;
    if old_team.is_some() {
        w.fire(old_team, "PlayerRemoved", vec![pv.clone()]);
    }
    if new_team.is_some() {
        w.fire(new_team, "PlayerAdded", vec![pv]);
    }
    Ok(())
}

pub fn install(lua: &Lua) -> mlua::Result<()> {
    let r = lua.create_table()?;
    r.set("stream_around", lua.create_function(|lua, (player, position): (Value, Value)| {
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
        let player = opt_inst(&player).ok_or_else(|| rt_err("Player expected"))?;
        let position = opt_ud::<LVector3>(&position)
            .ok_or_else(|| rt_err("Unable to cast value to Vector3"))?.0;
        let mut w = world(lua)?;
        let complete = Arc::new(AtomicBool::new(!w.has_peer));
        if w.has_peer {
            w.stream_requests.push(crate::replicate::StreamRequest {
                player, position, complete: complete.clone(),
            });
        }
        drop(w);
        lua.create_function(move |_, ()| Ok(complete.load(Ordering::Relaxed)))
    })?)?;
    r.set(
        "fire",
        lua.create_function(|lua, args: MultiValue| {
            let mut it = args.into_iter();
            let inst = it.next().and_then(|v| opt_inst(&v)).ok_or_else(|| rt_err("fire: instance expected"))?;
            let name = match it.next() {
                Some(Value::String(s)) => s.to_str()?.to_string(),
                _ => return Err(rt_err("fire: event name expected")),
            };
            world(lua)?.fire(inst, &name, it.collect());
            flush_immediate(lua);
            Ok(())
        })?,
    )?;
    for (fn_name, core_only) in [("fire_game", false), ("fire_core", true)] {
        r.set(
            fn_name,
            lua.create_function(move |lua, args: MultiValue| {
                let mut it = args.into_iter();
                let inst = it.next().and_then(|v| opt_inst(&v)).ok_or_else(|| rt_err("fire: instance expected"))?;
                let name = match it.next() {
                    Some(Value::String(s)) => s.to_str()?.to_string(),
                    _ => return Err(rt_err("fire: event name expected")),
                };
                let rest: Vec<Value> = it.collect();
                fire_filtered(lua, inst, &name, &rest, core_only);
                Ok(())
            })?,
        )?;
    }
    r.set(
        "create",
        lua.create_function(|lua, class: String| {
            let r = crate::runtime::ext::create_any(lua, &class)?;
            inst_value(lua, r)
        })?,
    )?;
    r.set("side", lua.create_function(|lua, ()| side_name(lua))?)?;
    r.set(
        "load_character",
        lua.create_function(|lua, p: Value| {
            if let Some(p) = opt_inst(&p) {
                world(lua)?.load_character.push(p);
            }
            Ok(())
        })?,
    )?;
    r.set(
        "kick",
        lua.create_function(|lua, (p, msg): (Value, String)| {
            // A player who already left (not in Players) can't be kicked:
            // nothing happens, as in Roblox.
            if let Some(r) = opt_inst(&p) {
                let gone = world(lua)?.d().dom.get_by_ref(r).is_none_or(|i| i.parent().is_none());
                if gone {
                    return Ok(());
                }
            }
            world(lua)?.kicks.push(msg.clone());
            world(lua)?.output.push((
                rustudio_core::log::Level::Info,
                if msg.is_empty() {
                    "You have been kicked by this experience or its moderators.".to_string()
                } else {
                    format!("You have been kicked by this experience or its moderators. Moderation message:  {msg}")
                },
            ));
            Ok(())
        })?,
    )?;
    r.set(
        "pages",
        lua.create_function(|lua, (inst, rows, size): (Value, Table, usize)| {
            let Some(r) = opt_inst(&inst) else { return Ok(()) };
            let mut pages = Vec::new();
            let mut cur = lua.create_table()?;
            for v in rows.sequence_values::<Value>() {
                cur.raw_push(v?)?;
                if cur.raw_len() >= size.max(1) {
                    pages.push(std::mem::replace(&mut cur, lua.create_table()?));
                }
            }
            if cur.raw_len() > 0 || pages.is_empty() {
                pages.push(cur);
            }
            super::pages::register_list(lua, r, pages, None)
        })?,
    )?;
    r.set(
        "web",
        lua.create_function(|lua, (kind, a, b): (String, Value, Value)| {
            let int = |v: &Value| match v {
                Value::Number(n) => *n as i64,
                Value::Integer(n) => *n,
                _ => 0,
            };
            let text = |v: &Value| match v {
                Value::String(s) => s.to_string_lossy().to_string(),
                _ => String::new(),
            };
            // Names and ids: batched with every other lookup meanwhile
            // (rustudio_account::users), kept in memory.
            let batched = |r: Option<Result<Value, String>>| -> mlua::Result<(i32, Value)> {
                Ok(match r {
                    Some(Ok(v)) => (0, v),
                    Some(Err(e)) => (1, Value::String(lua.create_string(e)?)),
                    None => (2, Value::Nil),
                })
            };
            match kind.as_str() {
                "id_by_name" => {
                    let r = rustudio_account::users::poll_id(&text(&a));
                    return batched(r.map(|r| r.map(|id| Value::Number(id as f64))));
                }
                "name_by_id" => {
                    let uid = int(&a);
                    let r = if uid <= 0 {
                        Some(Err(rustudio_account::users::UNKNOWN.to_string()))
                    } else {
                        rustudio_account::users::poll_user(uid as u64)
                    };
                    return batched(match r {
                        Some(Ok(u)) => Some(Ok(Value::String(lua.create_string(&u.name)?))),
                        Some(Err(e)) => Some(Err(e)),
                        None => None,
                    });
                }
                _ => {}
            }
            let (key, job) = match kind.as_str() {
                "groups" => (format!("groups:{}", int(&a)), web::groups(int(&a))),
                "friend" => (format!("friend:{}:{}", int(&a), int(&b)), web::friend_status(int(&a), int(&b))),
                "friends_online" => (format!("online:{}", int(&a)), web::friends_online(int(&a))),
                "friends" => (format!("friends:{}", int(&a)), web::friends(int(&a))),
                _ => return Err(rt_err(format!("unknown lookup {kind}"))),
            };
            Ok(match web::poll(&key, job) {
                web::Poll::Ready(v) => (0, json_to_lua(lua, &v)?),
                web::Poll::Failed(e) => (1, Value::String(lua.create_string(e)?)),
                web::Poll::Pending => (2, Value::Nil),
            })
        })?,
    )?;
    // Validate the Luau cache against the first service of its class, but do
    // not search all DataModel children on every access. Tree journal entries
    // tell us when the first-service ordering could have changed. A dropped
    // journal, changed document, or affected service falls back to the exact
    // same full search. CoreGui is deliberately never cached by the caller.
    let chat_service_watch = Mutex::new(ChatServiceWatch::default());
    r.set(
        "chat_service_cache_valid",
        lua.create_function(move |lua, (class, value): (String, Value)| {
            if !matches!(class.as_str(), "Chat" | "HttpService" | "Players" | "Teams" | "TextChatService") {
                return Ok(false);
            }
            let Some(r) = opt_inst(&value) else { return Ok(false) };
            let w = world(lua)?;
            let mut watch = chat_service_watch.lock().unwrap_or_else(|e| e.into_inner());
            Ok(watch.valid(w.d(), &class, r))
        })?,
    )?;
    let chat_version_watch = std::sync::Arc::new(Mutex::new(ChatVersionWatch::default()));
    let version_reader = chat_version_watch.clone();
    // One call, not valid-then-remember: the Luau cache asks every frame and a
    // validation that has to answer also needs to re-stamp, so two entries cost
    // two walks of the DataModel for one answer.
    r.set(
        "chat_version_cache_read",
        lua.create_function(move |lua, (value, cached): (Value, bool)| {
            let _scope = rustudio_core::bench::scope("pc_version_validate");
            let Some(service) = opt_inst(&value) else { return Ok(Value::Nil) };
            let w = world(lua)?;
            let mut watch = version_reader.lock().unwrap_or_else(|e| e.into_inner());
            Ok(match watch.cached_if_valid(w.d(), service) {
                Some(v) => Value::Boolean(v),
                None => Value::Nil,
            })
        })?,
    )?;
    r.set(
        "chat_version_cache_remember",
        lua.create_function(move |lua, (value, cached): (Value, bool)| {
            if let Some(service) = opt_inst(&value) {
                let w = world(lua)?;
                chat_version_watch
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remember_with(w.d(), service, cached);
            }
            Ok(())
        })?,
    )?;
    r.set(
        "core_gui",
        lua.create_function(|lua, ()| {
            let cg = {
                let mut w = world(lua)?;
                let d = w.dm();
                let root = d.dom.root_ref();
                match d.find_child(root, "CoreGui") {
                    Some(r) => r,
                    None => d.insert(root, rbx_dom_weak::InstanceBuilder::new("CoreGui").with_name("CoreGui")),
                }
            };
            inst_value(lua, cg)
        })?,
    )?;
    // Legacy chat must notice a competing CoreGui on the very next step,
    // including when it is renamed, enabled, removed or replaced. Inspect the
    // direct children in the document rather than creating a Luau array and
    // wrapping every unrelated CoreGui child on every frame.
    r.set(
        "other_core_chat_present",
        lua.create_function(|lua, (core, root, legacy, topbar): (Value, Value, Value, Value)| {
            let _s = rustudio_core::bench::scope("pc_chat_scan");
            let Some(core) = opt_inst(&core) else { return Ok(false) };
            let owned = [opt_inst(&root), opt_inst(&legacy), opt_inst(&topbar)];
            let w = world(lua)?;
            let d = w.d();
            let Some(parent) = d.dom.get_by_ref(core) else { return Ok(false) };
            Ok(parent.children().iter().any(|&r| {
                let Some(child) = d.dom.get_by_ref(r) else { return false };
                matches!(child.name.as_str(), "ExperienceChat" | "LegacyChat" | "Chat")
                    && !owned.contains(&Some(r))
                    && rustudio_core::doc::is_a(&child.class, "ScreenGui")
                    && matches!(d.prop(r, "Enabled"), Some(Variant::Bool(true)))
            }))
        })?,
    )?;
    r.set(
        "profile_ui_step",
        lua.create_function(|_, (f, dt): (Function, f64)| {
            let _s = rustudio_core::bench::scope("pc_ui_step");
            f.call::<()>(dt)
        })?,
    )?;
    r.set("profile_ensure_ui", lua.create_function(|lua, f: Function| {
        // used_memory is the same VM heap sampled by collectgarbage("count").
        // Sampling before/after does not prove a GC pause: incremental work can
        // happen without reducing the heap, or a drop can have other causes.
        let before = lua.used_memory();
        let result = {
            let _s = rustudio_core::bench::scope("pc_ensure_ui");
            f.call::<Value>(())
        };
        let after = lua.used_memory();
        rustudio_core::bench::add("pc_heap_before_kib", before as f64 / 1024.0, 1);
        rustudio_core::bench::add("pc_heap_after_kib", after as f64 / 1024.0, 1);
        rustudio_core::bench::add("pc_heap_decrease", if after < before { 1.0 } else { 0.0 }, 1);
        result
    })?)?;
    for (name, section) in [
        ("profile_tcs_enabled", "pc_tcs_enabled"),
        ("profile_core_active", "pc_core_active"),
        ("profile_other_chat", "pc_other_chat"),
    ] {
        r.set(name, lua.create_function(move |_, f: Function| {
            let _s = rustudio_core::bench::scope(section);
            f.call::<Value>(())
        })?)?;
    }
    r.set("profile_suppress", lua.create_function(|_, (f, on): (Function, bool)| {
        let _s = rustudio_core::bench::scope("pc_suppress");
        f.call::<()>(on)
    })?)?;
    r.set(
        "core_gui_enabled",
        lua.create_function(|lua, name: String| {
            Ok(!world(lua)?.core_gui_off.contains(&name))
        })?,
    )?;
    r.set(
        "is_focused",
        lua.create_function(|_, inst: Value| {
            Ok(opt_inst(&inst).is_some_and(|r| crate::gui::share().focus == Some(r)))
        })?,
    )?;
    r.set(
        "gui_box",
        lua.create_function(|lua, inst: Value| {
            if let Some(r) = opt_inst(&inst) {
                if let Some(b) = world(lua)?.input.gui_layout.get(&r).copied() {
                    return Ok((b.pos[0], b.pos[1], b.size[0], b.size[1]));
                }
            }
            Ok((0.0f32, 0.0f32, 0.0f32, 0.0f32))
        })?,
    )?;
    r.set(
        "viewport_size",
        lua.create_function(|lua, ()| {
            let s = world(lua)?.input.view_size;
            Ok((s[0], s[1]))
        })?,
    )?;
    r.set(
        "core_scripts_active",
        lua.create_function(|lua, ()| Ok(world(lua).is_ok_and(|w| !w.core_scripts.scripts.is_empty())))?,
    )?;
    // The fallback TopBar's hamburger asks the client to open its menu. With no
    // CoreScripts there is no SettingsHub to draw one, so the request goes to
    // the native menu (`game_menu.rs`, `toggle_game_menu`): Reset and Leave
    // live there, and on a phone they are the only way out of a game.
    //
    // It is a *request*, not a flag flipped here: the menu is the client's
    // (egui, on the frame thread), and this runs inside the client's Luau.
    r.set(
        "request_menu",
        lua.create_function(|_, ()| {
            crate::gui::share().menu_req = true;
            Ok(())
        })?,
    )?;
    let r_ui = r.clone();
    r.set(
        "load_ui",
        lua.create_function(move |lua, api: Value| {
            lua.load(LUAU_UI)
                .set_name("=rustudio.players_chat_ui")
                .call::<Value>((r_ui.clone(), api))
        })?,
    )?;
    let methods: Table = lua.globals().get("__rs_lua_methods")?;
    lua.load(LUAU)
        .set_name("=rustudio.players_chat")
        .call::<()>((methods.clone(), r))?;
    // LocalizationService's translators (yield in Roblox: one frame here).
    let loc_fn = lua.create_function(|lua, (scope, locale): (Value, String)| {
        loc::new_translator(lua, None, &locale)
    })?;
    lua.globals().set("__rs_pc_translator", loc_fn)?;
    lua.load(
        r#"
local M = __rs_lua_methods
local function player_locale(p)
    local ok, l = pcall(function() return p.LocaleId end)
    return ok and l or "en-us"
end
M.GetTranslatorForPlayerAsync = function(self, player)
    if typeof(player) ~= "Instance" or not player:IsA("Player") then error("Unable to cast value to Object", 0) end
    task.wait()
    -- (Studio, measured: an unpublished place has no cloud tables.)
    if game.GameId == 0 then error("Publishing the game is required to use GetTranslatorForPlayerAsync API.", 0) end
    return __rs_pc_translator(nil, player_locale(player))
end
M.GetTranslatorForPlayer = function(self, player)
    if typeof(player) ~= "Instance" or not player:IsA("Player") then error("Unable to cast value to Object", 0) end
    return __rs_pc_translator(nil, player_locale(player))
end
M.GetTranslatorForLocaleAsync = function(self, locale)
    if type(locale) ~= "string" then error("Argument 1 missing or nil", 0) end
    task.wait()
    return __rs_pc_translator(nil, locale)
end
-- The player's country from their locale (Studio's test player: US).
M.GetCountryRegionForPlayerAsync = function(self, player)
    if typeof(player) ~= "Instance" or not player:IsA("Player") then error("Unable to cast value to Object", 0) end
    task.wait()
    local l = player_locale(player)
    local region = l:match("%-(%a%a)$")
    return region and region:upper() or "US"
end
"#,
    )
    .set_name("=rustudio.players_chat.loc")
    .exec()?;
    Ok(())
}

pub fn step(lua: &Lua, dt: f64) -> mlua::Result<()> {
    // No chat session in the edit DataModel (the plugin host's VM): the
    // channels, commands and TextSources are made by Play.
    if world(lua).map_or(true, |w| w.mode == RunMode::Edit) {
        return Ok(());
    }
    let f: Option<Function> = lua.globals().get("__rs_pc_step").ok();
    if let Some(f) = f {
        if let Err(e) = f.call::<()>(dt) {
            world(lua)?.output.push((rustudio_core::log::Level::Error, crate::runtime::error_message(&e)));
        }
    }
    Ok(())
}

// ------------------------------------------------- play session (play_game.rs)

/// The signed-in account's identity fields for Play's local player.
#[derive(Clone, Copy, Debug, Default)]
pub struct Identity {
    pub account_age: i32,
    pub verified: bool,
    pub premium: bool,
}

/// Fetches `uid`'s identity through the login session (waits up to `max`;
/// kept for the process). None when signed out or unreachable.
pub fn account_identity(uid: i64, max: std::time::Duration) -> Option<Identity> {
    let t0 = std::time::Instant::now();
    loop {
        match web::poll(&format!("identity:{uid}"), web::identity(uid)) {
            web::Poll::Ready(v) => {
                return Some(Identity {
                    account_age: v["AccountAge"].as_i64().unwrap_or(0) as i32,
                    verified: v["HasVerifiedBadge"].as_bool().unwrap_or(false),
                    premium: v["Premium"].as_bool().unwrap_or(false),
                })
            }
            web::Poll::Failed(_) => return None,
            web::Poll::Pending if t0.elapsed() < max => std::thread::sleep(std::time::Duration::from_millis(20)),
            web::Poll::Pending => return None,
        }
    }
}

/// A line or command the local player sent (TextChannel:SendAsync, whisper,
/// or legacy chat), to carry to the server runtime.
pub struct Outgoing {
    pub kind: String,
    pub channel: Option<Ref>,
    pub text: String,
    pub raw_text: String,
    pub metadata: String,
    pub id: String,
    pub target_uid: i64,
}

/// The client's queued SendAsync / chat messages.
pub fn take_outgoing(lua: &Lua) -> Vec<Outgoing> {
    let Ok(t) = lua.globals().get::<Table>("__rs_pc_outbox") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for v in t.clone().sequence_values::<Table>().flatten() {
        let kind: String = v.get("kind").unwrap_or_else(|_| "msg".to_string());
        let channel = v.get::<Value>("channel").ok().and_then(|c| opt_inst(&c));
        let text: String = v.get("text").unwrap_or_default();
        let raw_text: String = v.get("raw_text").unwrap_or_else(|_| text.clone());
        out.push(Outgoing {
            kind,
            channel,
            text,
            raw_text,
            metadata: v.get("metadata").unwrap_or_default(),
            id: v.get("id").unwrap_or_default(),
            target_uid: v.get("target_uid").unwrap_or(0),
        });
    }
    let _ = t.clear();
    out
}

/// The server runtime receives a message: Player.Chatted, commands,
/// ShouldDeliverCallback. Returns the user ids it's delivered to.
pub fn server_receive(lua: &Lua, player: Ref, channel: Option<Ref>, m: &Outgoing) -> Vec<i64> {
    let f: Function = match lua.globals().get("__rs_pc_server_receive") {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let res = (|| -> mlua::Result<Vec<i64>> {
        let ch_val = match channel {
            Some(c) => inst_value(lua, c)?,
            None => Value::Nil,
        };
        let ids: Table = f.call((
            inst_value(lua, player)?,
            ch_val,
            m.kind.as_str(),
            m.text.as_str(),
            m.raw_text.as_str(),
            m.metadata.as_str(),
            m.id.as_str(),
            m.target_uid,
        ))?;
        Ok(ids.sequence_values::<i64>().flatten().collect())
    })();
    match res {
        Ok(v) => v,
        Err(e) => {
            if let Ok(mut w) = world(lua) {
                w.output.push((rustudio_core::log::Level::Error, crate::runtime::error_message(&e)));
            }
            Vec::new()
        }
    }
}

/// The client runtime receives a delivered message (MessageReceived, the
/// CoreGui window line, and the BubbleChat BillboardGui).
pub fn client_receive(lua: &Lua, channel: Option<Ref>, sender: i64, m: &Outgoing) {
    let Ok(f) = lua.globals().get::<Function>("__rs_pc_client_receive") else {
        return;
    };
    let r = (|| -> mlua::Result<()> {
        let ch_val = match channel {
            Some(c) => inst_value(lua, c)?,
            None => Value::Nil,
        };
        f.call::<()>((
            ch_val,
            sender,
            m.kind.as_str(),
            m.text.as_str(),
            m.raw_text.as_str(),
            m.metadata.as_str(),
            m.id.as_str(),
        ))
    })();
    if let Err(e) = r {
        if let Ok(mut w) = world(lua) {
            w.output.push((rustudio_core::log::Level::Error, crate::runtime::error_message(&e)));
        }
    }
}

/// Programmatic chat input (e.g. emote wheel "/e wave"): goes through
/// TextChatService's target channel or legacy chat.
pub fn chat_input(lua: &Lua, text: &str) -> bool {
    let Ok(f) = lua.globals().get::<Function>("__rs_pc_chat_input") else {
        return false;
    };
    f.call::<bool>(text).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustudio_core::doc::Document;

    #[test]
    fn default_enum_values_match_lua_and_are_interned_per_vm() {
        let mut doc = Document::new_place();
        doc.ensure_services();
        let rt = Runtime::new().expect("runtime");
        rt.enter(World::new(doc, RunMode::Play));
        rt.bind_globals().expect("globals");
        for (kind, name) in [
            ("ChatVersion", "LegacyChatService"),
            ("ChatMode", "TextAndMenu"),
            ("ChatRestrictionStatus", "NotRestricted"),
            ("Font", "BuilderSansMedium"),
            ("HorizontalAlignment", "Left"),
            ("KeyCode", "Slash"),
            ("RolloutState", "Disabled"),
        ] {
            let from_rust = enum_val(&rt.lua, kind, name).unwrap();
            let from_lua: Value = rt.lua.load(format!("return Enum.{kind}.{name}")).eval().unwrap();
            rt.lua.globals().set("enum_rust", from_rust).unwrap();
            rt.lua.globals().set("enum_lua", from_lua).unwrap();
            assert!(rt.lua.load("return rawequal(enum_rust, enum_lua)").eval::<bool>().unwrap(), "{kind}.{name}");
        }
    }

    /// A kick belongs to the VM that made it: a stopping Play's kick (its
    /// PlayerRemoving → session end → Kick) must not reach the next Play.
    #[test]
    fn kicks_stay_in_their_own_session() {
        let session = || {
            let mut doc = Document::new_place();
            doc.ensure_services();
            let rt = Runtime::new().expect("runtime");
            rt.enter(World::new(doc, RunMode::Play));
            rt.bind_globals().expect("globals");
            rt
        };
        let old = session();
        // (command-bar identity: a game script can't create a Player)
        crate::runtime::security::with_main_identity(&old.lua, crate::runtime::security::COMMAND, || {
            old.lua
                .load(r#"local p = Instance.new("Player") p.Parent = game:GetService("Players") p:Kick("from the old session")"#)
                .exec()
        })
        .expect("kick");
        let new = session();
        assert_eq!(take_kick(&new.lua), None, "a new session starts with no kick");
        assert_eq!(take_kick(&old.lua).as_deref(), Some("from the old session"));
        assert_eq!(take_kick(&old.lua), None, "taken once");
    }

    #[test]
    fn live_core_scripts_suppress_preexisting_fallback_chat_and_restore_it() {
        let mut doc = Document::new_place();
        doc.ensure_services();
        let rt = Runtime::new().expect("runtime");
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        rt.enter(w);
        rt.bind_globals().expect("globals");
        step(&rt.lua, 1.0 / 60.0).unwrap();
        let (core, chat, topbar) = {
            let w = world(&rt.lua).unwrap();
            let d = w.d();
            let core = d.find_child(d.dom.root_ref(), "CoreGui").unwrap();
            let chat = d.find_named(core, "ExperienceChat").expect("fallback chat");
            let topbar = d.find_named(core, "TopBarApp").expect("fallback topbar");
            (core, chat, topbar)
        };
        {
            let mut w = world(&rt.lua).unwrap();
            w.core_scripts.scripts.insert("StarterScript".into(), std::sync::Arc::from([0u8].as_slice()));
        }
        step(&rt.lua, 1.0 / 60.0).unwrap();
        {
            let w = world(&rt.lua).unwrap();
            let d = w.d();
            assert_eq!(d.find_named(core, "ExperienceChat"), None);
            assert_eq!(d.find_named(core, "RustudioFallbackExperienceChat"), Some(chat));
            assert_eq!(d.prop(chat, "Enabled"), Some(Variant::Bool(false)));
            assert_eq!(d.prop(topbar, "Enabled"), Some(Variant::Bool(false)));
        }
        world(&rt.lua).unwrap().core_scripts.scripts.clear();
        step(&rt.lua, 1.0 / 60.0).unwrap();
        let w = world(&rt.lua).unwrap();
        assert_eq!(w.d().find_named(core, "ExperienceChat"), Some(chat));
        assert_eq!(w.d().prop(chat, "Enabled"), Some(Variant::Bool(true)));
        assert_eq!(w.d().prop(topbar, "Enabled"), Some(Variant::Bool(true)));
    }

    #[test]
    fn chat_service_watch_tracks_reorders_and_journal_resets() {
        use rbx_dom_weak::InstanceBuilder;
        let mut d = Document::empty();
        let root = d.dom.root_ref();
        let class = "TextChatService";
        let first = d.dom.insert(root, InstanceBuilder::new(class));
        d.mark_tree(first);
        let mut watch = ChatServiceWatch::default();
        assert!(watch.valid(&d, class, first));
        let scans = rustudio_core::bench::section_total("pc_service_rescan").1;
        let other = d.dom.insert(root, InstanceBuilder::new("Folder"));
        d.mark_tree(other);
        assert!(watch.valid(&d, class, first));
        assert_eq!(rustudio_core::bench::section_total("pc_service_rescan").1, scans,
            "unrelated tree changes must not rescan the root");
        let second = d.dom.insert(root, InstanceBuilder::new(class));
        d.mark_tree(second);
        assert!(watch.valid(&d, class, first));
        // Moving the first service away and back before the next check moves
        // it behind the duplicate, even though its final parent is the root.
        d.dom.transfer_within(first, other);
        d.mark_tree(first);
        d.dom.transfer_within(first, root);
        d.mark_tree(first);
        assert!(!watch.valid(&d, class, first));
        assert!(watch.valid(&d, class, second));
        let scans = rustudio_core::bench::section_total("pc_service_rescan").1;
        d.mark_all();
        assert!(watch.valid(&d, class, second));
        assert_eq!(rustudio_core::bench::section_total("pc_service_rescan").1, scans + 1,
            "lost marks must trigger full validation");
        d.dom.destroy(second);
        d.mark_tree(second);
        assert!(!watch.valid(&d, class, second));
        assert!(watch.valid(&d, class, first));
        let replacement = Document::new_place();
        assert!(!watch.valid(&replacement, class, first), "a cache cannot cross documents");
    }

    #[test]
    fn chat_service_watch_synthetic_large_root_benchmark() {
        use rbx_dom_weak::InstanceBuilder;
        let mut d = Document::empty();
        let root = d.dom.root_ref();
        for _ in 0..10_000 {
            d.dom.insert(root, InstanceBuilder::new("Folder"));
        }
        let service = d.dom.insert(root, InstanceBuilder::new("TextChatService"));
        d.mark_tree(service);
        let mut watch = ChatServiceWatch::default();
        assert!(watch.valid(&d, "TextChatService", service));
        let started = std::time::Instant::now();
        for _ in 0..100 {
            assert_eq!(d.find_child(root, "TextChatService"), Some(service));
        }
        let baseline = started.elapsed();
        let scans = rustudio_core::bench::section_total("pc_service_rescan").1;
        let started = std::time::Instant::now();
        for _ in 0..100 {
            assert!(watch.valid(&d, "TextChatService", service));
        }
        let cached = started.elapsed();
        assert_eq!(rustudio_core::bench::section_total("pc_service_rescan").1, scans);
        eprintln!("chat service synthetic: 100 root scans={baseline:?}, watched hits={cached:?}; 10000 other root children");
    }

    #[test]
    fn chat_version_watch_invalidates_on_property_tree_and_journal_changes() {
        let mut d = Document::new_place();
        d.ensure_services();
        let root = d.dom.root_ref();
        let service = d.find_child(root, "TextChatService").unwrap();
        let mut watch = ChatVersionWatch::default();
        assert!(!watch.valid(&d, service));
        watch.remember(&d, service);
        assert!(watch.valid(&d, service));
        d.mark_prop(service, rbx_dom_weak::ustr("CreateDefaultCommands"));
        assert!(watch.valid(&d, service));
        // The place switching chat systems: this is what invalidates, and it
        // is why the check reads the journal at all rather than only the value
        // (a mark says a write happened; the value alone can miss a change
        // made and undone between two steps).
        d.mark_prop(service, rbx_dom_weak::ustr("ChatVersion"));
        assert!(!watch.valid(&d, service));
        // (A fresh read re-stamps: the base moved with the journal reset, so
        // the next step is a hit rather than another walk.)
        watch.remember(&d, service);
        assert!(watch.valid(&d, service));
        d.mark_all();
        assert!(!watch.valid(&d, service));
        watch.remember(&d, service);
        assert!(watch.valid(&d, service));
        d.mark_tree(root);
        assert!(!watch.valid(&d, service));
        watch.remember(&d, service);
        d.dom.destroy(service);
        assert!(!watch.valid(&d, service));
    }

    /// A live session chats constantly: messages mark the journal and the
    /// client's own tree edits bump `revision`, neither of which can change
    /// ChatVersion. Both used to answer "unclean", and the next step walked the
    /// DataModel again (10-17 ms of a frame in the second capture).
    #[test]
    fn chat_traffic_does_not_invalidate_the_chat_version_answer() {
        let mut d = Document::new_place();
        d.ensure_services();
        let root = d.dom.root_ref();
        let service = d.find_child(root, "TextChatService").unwrap();
        let general = d.dom.insert(
            service,
            rbx_dom_weak::InstanceBuilder::new("TextChannel").with_name("RBXGeneral"),
        );
        // Start from LegacyChatService, so the switch below is a real change.
        let legacy = LEnumItem::from_name("ChatVersion", "LegacyChatService").unwrap().value;
        if let Some(inst) = d.dom.get_by_ref_mut(service) {
            inst.properties
                .insert(rbx_dom_weak::ustr("ChatVersion"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(legacy)));
        }
        let mut watch = ChatVersionWatch::default();
        assert_eq!(watch.cached_if_valid(&d, service), None);
        watch.remember_with(&d, service, true);
        assert_eq!(watch.cached_if_valid(&d, service), Some(true));
        // A message: a mark on the channel, not on the service.
        d.mark_prop(general, rbx_dom_weak::ustr("DisplaySystemMessage"));
        assert_eq!(watch.cached_if_valid(&d, service), Some(true));
        // The place switching chat systems is what must invalidate.
        let modern = LEnumItem::from_name("ChatVersion", "TextChatService").unwrap().value;
        d.set_prop_live(service, rbx_dom_weak::ustr("ChatVersion"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(modern)));
        assert_eq!(watch.cached_if_valid(&d, service), None);
    }

    #[test]
    fn chat_version_changes_update_fallback_on_next_step() {
        let mut doc = Document::new_place();
        doc.ensure_services();
        let service = doc.find_child(doc.dom.root_ref(), "TextChatService").unwrap();
        let legacy = LEnumItem::from_name("ChatVersion", "LegacyChatService").unwrap().value;
        let modern = LEnumItem::from_name("ChatVersion", "TextChatService").unwrap().value;
        doc.set_prop_live(service, rbx_dom_weak::ustr("ChatVersion"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(legacy)));
        let rt = Runtime::new().expect("runtime");
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        w.core_scripts.scripts.insert("StarterScript".into(), std::sync::Arc::from([0u8].as_slice()));
        rt.enter(w);
        rt.bind_globals().expect("globals");
        step(&rt.lua, 1.0 / 60.0).unwrap();
        let fallback = {
            let w = world(&rt.lua).unwrap();
            let core = w.d().find_child(w.d().dom.root_ref(), "CoreGui").unwrap();
            w.d().find_named(core, "LegacyChat").unwrap()
        };
        assert_eq!(world(&rt.lua).unwrap().d().prop(fallback, "Enabled"), Some(Variant::Bool(true)));
        for (version, expected) in [(modern, false), (legacy, true)] {
            world(&rt.lua).unwrap().dm().set_prop_live(service, rbx_dom_weak::ustr("ChatVersion"),
                Variant::Enum(rbx_dom_weak::types::Enum::from_u32(version)));
            step(&rt.lua, 1.0 / 60.0).unwrap();
            assert_eq!(world(&rt.lua).unwrap().d().prop(fallback, "Enabled"), Some(Variant::Bool(expected)));
        }
    }

    #[test]
    fn cached_chat_service_tracks_replacement() {
        let mut doc = Document::new_place();
        doc.ensure_services();
        let tcs = doc.find_child(doc.dom.root_ref(), "TextChatService").unwrap();
        let legacy = LEnumItem::from_name("ChatVersion", "LegacyChatService").unwrap().value;
        let modern = LEnumItem::from_name("ChatVersion", "TextChatService").unwrap().value;
        doc.set_prop_live(tcs, rbx_dom_weak::ustr("ChatVersion"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(legacy)));
        let rt = Runtime::new().expect("runtime");
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        w.core_scripts.scripts.insert("StarterScript".into(), std::sync::Arc::from([0u8].as_slice()));
        rt.enter(w);
        rt.bind_globals().expect("globals");
        step(&rt.lua, 1.0 / 60.0).unwrap();
        let fallback = {
            let w = world(&rt.lua).unwrap();
            let core = w.d().find_child(w.d().dom.root_ref(), "CoreGui").unwrap();
            let fallback = w.d().find_named(core, "LegacyChat").unwrap();
            assert_eq!(w.d().prop(fallback, "Enabled"), Some(Variant::Bool(true)));
            fallback
        };
        {
            let mut w = world(&rt.lua).unwrap();
            let d = w.dm();
            let root = d.dom.root_ref();
            d.dom.destroy(tcs);
            d.dom.insert(root, rbx_dom_weak::InstanceBuilder::new("TextChatService")
                .with_property("ChatVersion", Variant::Enum(rbx_dom_weak::types::Enum::from_u32(modern))));
            // Direct WeakDom edits bypass Document's cache and journal hooks.
            // Announce the bulk replacement just as other direct edits must.
            d.mark_all();
        }
        step(&rt.lua, 1.0 / 60.0).unwrap();
        assert_eq!(world(&rt.lua).unwrap().d().prop(fallback, "Enabled"), Some(Variant::Bool(false)));
    }

    #[test]
    fn legacy_fallback_stays_until_another_core_chat_gui_appears() {
        let mut doc = Document::new_place();
        doc.ensure_services();
        let tcs = doc.find_child(doc.dom.root_ref(), "TextChatService").unwrap();
        doc.set_prop_live(tcs, rbx_dom_weak::ustr("ChatVersion"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(0)));
        let rt = Runtime::new().expect("runtime");
        let mut w = World::new(doc, RunMode::Client);
        w.side = Side::Client;
        w.core_scripts.scripts.insert("StarterScript".into(), std::sync::Arc::from([0u8].as_slice()));
        rt.enter(w);
        rt.bind_globals().expect("globals");
        step(&rt.lua, 1.0 / 60.0).unwrap();
        let (core, fallback, other) = {
            let mut w = world(&rt.lua).unwrap();
            let errors = format!("{:?}", w.output);
            let d = w.dm();
            let core = d.find_child(d.dom.root_ref(), "CoreGui").unwrap();
            let fallback = d.find_named(core, "LegacyChat").unwrap_or_else(|| panic!("fallback legacy chat; errors: {errors}"));
            assert_eq!(d.prop(fallback, "Enabled"), Some(Variant::Bool(true)));
            assert_eq!(d.find_named(core, "TopBarApp"), None, "no duplicate fallback top bar");
            let other = d.dom.insert(core, rbx_dom_weak::InstanceBuilder::new("ScreenGui")
                .with_name("Chat").with_property("Enabled", Variant::Bool(true)));
            (core, fallback, other)
        };
        step(&rt.lua, 1.0 / 60.0).unwrap();
        assert_eq!(world(&rt.lua).unwrap().d().prop(fallback, "Enabled"), Some(Variant::Bool(false)));
        world(&rt.lua).unwrap().dm().set_prop_live(other, rbx_dom_weak::ustr("Enabled"), Variant::Bool(false));
        step(&rt.lua, 1.0 / 60.0).unwrap();
        {
            let w = world(&rt.lua).unwrap();
            assert_eq!(w.d().find_named(core, "LegacyChat"), Some(fallback));
            assert_eq!(w.d().prop(fallback, "Enabled"), Some(Variant::Bool(true)));
        }
        // A renamed or removed competing GUI must be observed immediately;
        // duplicate names and an enabled default must work too.
        {
            let mut w = world(&rt.lua).unwrap();
            let d = w.dm();
            d.set_prop_live(other, rbx_dom_weak::ustr("Enabled"), Variant::Bool(true));
            d.dom.get_by_ref_mut(other).unwrap().name = "Unrelated".into();
        }
        step(&rt.lua, 1.0 / 60.0).unwrap();
        assert_eq!(world(&rt.lua).unwrap().d().prop(fallback, "Enabled"), Some(Variant::Bool(true)));
        {
            let mut w = world(&rt.lua).unwrap();
            w.dm().dom.get_by_ref_mut(other).unwrap().name = "LegacyChat".into();
        }
        step(&rt.lua, 1.0 / 60.0).unwrap();
        assert_eq!(world(&rt.lua).unwrap().d().prop(fallback, "Enabled"), Some(Variant::Bool(false)));
        world(&rt.lua).unwrap().dm().dom.destroy(other);
        step(&rt.lua, 1.0 / 60.0).unwrap();
        assert_eq!(world(&rt.lua).unwrap().d().prop(fallback, "Enabled"), Some(Variant::Bool(true)));
        let default_enabled = world(&rt.lua).unwrap().dm().dom.insert(
            core, rbx_dom_weak::InstanceBuilder::new("ScreenGui").with_name("Chat"),
        );
        let competing = matches!(world(&rt.lua).unwrap().d().prop(default_enabled, "Enabled"), Some(Variant::Bool(true)));
        step(&rt.lua, 1.0 / 60.0).unwrap();
        assert_eq!(world(&rt.lua).unwrap().d().prop(fallback, "Enabled"), Some(Variant::Bool(!competing)));
        world(&rt.lua).unwrap().dm().dom.destroy(default_enabled);
        step(&rt.lua, 1.0 / 60.0).unwrap();
        assert_eq!(world(&rt.lua).unwrap().d().prop(fallback, "Enabled"), Some(Variant::Bool(true)));
    }

    #[test]
    fn text_chat_defaults_and_callbacks_match_studio() {
        let mut doc = Document::new_place();
        doc.ensure_services();
        let rt = Runtime::new().expect("runtime");
        rt.enter(World::new(doc, RunMode::Play));
        rt.bind_globals().expect("globals");
        // Step server setup once to create configs, default channels & commands
        step(&rt.lua, 1.0 / 60.0).expect("step");
        let res: String = rt
            .lua
            .load(
                r#"
                local T = game:GetService("TextChatService")
                local C = game:GetService("Chat")
                assert(T.ChatVersion == Enum.ChatVersion.TextChatService, "ChatVersion")
                assert(T.CreateDefaultTextChannels == true, "CreateDefaultTextChannels")
                assert(T.CreateDefaultCommands == true, "CreateDefaultCommands")
                assert(T.ChatTranslationEnabled == true, "ChatTranslationEnabled")
                assert(C.LoadDefaultChat == true, "LoadDefaultChat")
                assert(C.BubbleChatEnabled == false, "BubbleChatEnabled")

                local cwc = T:FindFirstChildOfClass("ChatWindowConfiguration")
                local cib = T:FindFirstChildOfClass("ChatInputBarConfiguration")
                local ctc = T:FindFirstChildOfClass("ChannelTabsConfiguration")
                local bcc = T:FindFirstChildOfClass("BubbleChatConfiguration")
                assert(cwc and cib and ctc and bcc, "all 4 configs")
                assert(cwc.TextSize == 18 and cwc.FontFace.Family:find("BuilderSans", 1, true), "cwc defaults")
                assert(cib.TextSize == 18 and cib.KeyboardKeyCode == Enum.KeyCode.Slash, "cib defaults")
                assert(ctc.Enabled == false and ctc.BackgroundTransparency == 0 and ctc.TextStrokeTransparency == 1, "ctc defaults")
                assert(bcc.TextSize == 20 and bcc.MaxBubbles == 3 and bcc.MinimizeDistance == 40 and bcc.MaxDistance == 100, "bcc defaults")
                assert(bcc:FindFirstChildOfClass("UIGradient") and bcc:FindFirstChildOfClass("ImageLabel")
                    and bcc:FindFirstChildOfClass("UICorner") and bcc:FindFirstChildOfClass("UIPadding"), "bcc children")

                -- ChatWindowMessageProperties is NotCreatable; DeriveNewMessageProperties copies CWC
                assert(not pcall(function() return Instance.new("ChatWindowMessageProperties") end), "cwmp not creatable")
                local derived = cwc:DeriveNewMessageProperties()
                assert(derived.TextSize == 18 and derived.PrefixTextProperties == nil, "derived")
                local bmp = Instance.new("BubbleChatMessageProperties")
                assert(bmp.TextSize == 16 and bmp.TailVisible == true, "bmp defaults")

                -- Read-only guards
                assert(not pcall(function() cib.IsFocused = true end), "IsFocused ro")
                assert(not pcall(function() cwc.AbsoluteSize = Vector2.zero end), "AbsoluteSize ro")

                -- Default channels & 9 default commands
                local tcf = T:FindFirstChild("TextChannels")
                local cmdf = T:FindFirstChild("TextChatCommands")
                assert(tcf and tcf:FindFirstChild("RBXGeneral") and tcf:FindFirstChild("RBXSystem"), "default channels")
                assert(cmdf and #cmdf:GetChildren() == 9, "9 default commands")

                -- Legacy Chat callbacks & SetBubbleChatSettings validation
                assert(not pcall(function() C:SetBubbleChatSettings(123) end), "bad bcs")
                C:SetBubbleChatSettings({ MaxBubbles = 5, BubbleDuration = 10 })
                assert(bcc.MaxBubbles == 5 and bcc.BubbleDuration == 10, "bcs synced")
                C:RegisterChatCallback(Enum.ChatCallbackType.OnServerReceivingMessage, function(x) return x + 1 end)
                assert(C:InvokeChatCallback(Enum.ChatCallbackType.OnServerReceivingMessage, 9) == 10, "chat cb")
                return "ok"
                "#,
            )
            .eval()
            .expect("luau chat unit test");
        assert_eq!(res, "ok");
    }

    /// A player's message comes with the default PrefixText the Roblox
    /// client gives it: the sender's DisplayName and a colon in its name
    /// colour as rich text, the colour its Name hashes to (Roblox's classic
    /// palette) or, on a team, the team's colour. ExpChat draws it as it is.
    #[test]
    fn message_prefix_is_the_sender_name_in_its_colour() {
        let mut doc = Document::new_place();
        doc.ensure_services();
        let root = doc.dom.root_ref();
        let players = doc.find_child(root, "Players").unwrap();
        let teams = doc.find_child(root, "Teams").unwrap();
        let red = doc.dom.insert(
            teams,
            rbx_dom_weak::InstanceBuilder::new("Team")
                .with_name("Red")
                .with_property("TeamColor", Variant::BrickColor(rbx_dom_weak::types::BrickColor::ReallyRed)),
        );
        let player = |name: &str, display: &str, id: i64| {
            rbx_dom_weak::InstanceBuilder::new("Player")
                .with_name(name)
                .with_property("DisplayName", display.to_string())
                .with_property("UserId", Variant::Int64(id))
        };
        doc.dom.insert(players, player("Builderman", "Builder", 156));
        doc.dom.insert(
            players,
            player("Teamed", "OnRed", 157).with_property("Team", Variant::Ref(red)).with_property("TeamColor", Variant::BrickColor(rbx_dom_weak::types::BrickColor::ReallyRed)),
        );
        let rt = Runtime::new().expect("runtime");
        rt.enter(World::new(doc, RunMode::Play));
        rt.bind_globals().expect("globals");
        step(&rt.lua, 1.0 / 60.0).expect("step");
        let res: String = rt
            .lua
            .load(
                r#"
                local T = game:GetService("TextChatService")
                local general = T:FindFirstChild("TextChannels"):FindFirstChild("RBXGeneral")
                local got = {}
                T.MessageReceived:Connect(function(m) table.insert(got, m.PrefixText) end)
                __rs_pc_client_receive(general, 156, "text", "hi", "hi", "", "m1")
                __rs_pc_client_receive(general, 157, "text", "hi", "hi", "", "m2")
                return table.concat(got, "|")
                "#,
            )
            .eval()
            .expect("messages");
        assert_eq!(res, r##"<font color="#6b327c">Builder:</font>|<font color="#ff0000">OnRed:</font>"##);
    }

    #[test]
    fn player_team_and_team_color_sync() {
        let mut doc = Document::new_place();
        doc.ensure_services();
        let teams = doc.find_child(doc.dom.root_ref(), "Teams").unwrap();
        let players = doc.find_child(doc.dom.root_ref(), "Players").unwrap();
        let red_bc = rbx_dom_weak::types::BrickColor::ReallyRed;
        let blu_bc = rbx_dom_weak::types::BrickColor::ReallyBlue;
        let spec_bc = rbx_dom_weak::types::BrickColor::White;
        doc.dom.insert(
            teams,
            rbx_dom_weak::InstanceBuilder::new("Team")
                .with_name("RED")
                .with_property("TeamColor", Variant::BrickColor(red_bc)),
        );
        doc.dom.insert(
            teams,
            rbx_dom_weak::InstanceBuilder::new("Team")
                .with_name("BLU")
                .with_property("TeamColor", Variant::BrickColor(blu_bc)),
        );
        let spec = doc.dom.insert(
            teams,
            rbx_dom_weak::InstanceBuilder::new("Team")
                .with_name("Spectator")
                .with_property("TeamColor", Variant::BrickColor(spec_bc)),
        );
        doc.dom.insert(
            players,
            rbx_dom_weak::InstanceBuilder::new("Player")
                .with_name("P1")
                .with_property("Team", Variant::Ref(spec))
                .with_property("TeamColor", Variant::BrickColor(spec_bc))
                .with_property("Neutral", Variant::Bool(false)),
        );
        let rt = Runtime::new().expect("runtime");
        rt.enter(World::new(doc, RunMode::Play));
        rt.bind_globals().expect("globals");
        let res: String = rt
            .lua
            .load(
                r#"
                local P = game:GetService("Players"):FindFirstChild("P1")
                local T = game:GetService("Teams")
                local log = {}
                T.RED.PlayerAdded:Connect(function(p) table.insert(log, "+RED:" .. p.Name) end)
                T.RED.PlayerRemoved:Connect(function(p) table.insert(log, "-RED:" .. p.Name) end)
                T.Spectator.PlayerRemoved:Connect(function(p) table.insert(log, "-Spec:" .. p.Name) end)
                local teamChanged = 0
                P:GetPropertyChangedSignal("Team"):Connect(function() teamChanged += 1 end)

                -- Setting TeamColor while not Neutral updates Team and fires Team signals
                P.TeamColor = BrickColor.new(1, 0, 0)
                assert(P.Team == T.RED, "TeamColor -> Team RED")
                assert(#T.RED:GetPlayers() == 1 and T.RED:GetPlayers()[1] == P, "RED GetPlayers")
                assert(teamChanged == 1, "Team signal fired")

                -- Setting Team updates TeamColor and Neutral
                P.Team = T.BLU
                assert(P.TeamColor == T.BLU.TeamColor and P.Neutral == false, "Team -> TeamColor BLU")
                assert(#T.RED:GetPlayers() == 0 and #T.BLU:GetPlayers() == 1, "BLU GetPlayers")

                -- Setting Neutral = true clears Team; setting Neutral = false restores Team from TeamColor
                P.Neutral = true
                assert(P.Team == nil, "Neutral true clears Team")
                P.TeamColor = BrickColor.new(1, 0, 0)
                assert(P.Team == nil, "TeamColor while Neutral stays nil")
                P.Neutral = false
                assert(P.Team == T.RED, "Neutral false resolves Team from TeamColor")

                -- Setting Team = nil sets Neutral = true
                P.Team = nil
                assert(P.Neutral == true and P.Team == nil, "Team nil sets Neutral")
                return table.concat(log, ",")
                "#,
            )
            .eval()
            .expect("team sync test");
        assert!(res.contains("-Spec:P1") && res.contains("+RED:P1") && res.contains("-RED:P1"), "got {res}");
    }
}

#[cfg(test)]
mod removed_player_tests {
    use rbx_dom_weak::types::{Enum, Variant};
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_core::doc::Document;
    use rustudio_core::log::Level;

    use crate::runtime::*;

    /// Replication's delete removes a Player that left from the server
    /// side's DataModel outright (no Destroy, no Lua). The server's chat
    /// step still drops that player's TextSources, without touching the
    /// removed Player ("attempt to use an Instance that no longer exists"
    /// every frame before).
    #[test]
    fn chat_sources_of_a_removed_player_go_without_errors() {
        let mut d = Document::new_place();
        let root = d.dom.root_ref();
        let players = d.find_child(root, "Players").unwrap_or_else(|| d.dom.insert(root, InstanceBuilder::new("Players").with_name("Players")));
        let player = d.dom.insert(
            players,
            InstanceBuilder::new("Player").with_name("Leaver").with_property("UserId", Variant::Int64(42)),
        );
        let tcs = d
            .find_child(root, "TextChatService")
            .unwrap_or_else(|| d.dom.insert(root, InstanceBuilder::new("TextChatService").with_name("TextChatService")));
        if let Some(i) = d.dom.get_by_ref_mut(tcs) {
            i.properties.insert("ChatVersion".into(), Variant::Enum(Enum::from_u32(1)));
            i.properties.insert("CreateDefaultTextChannels".into(), Variant::Bool(true));
        }
        let rt = Runtime::new().unwrap();
        let mut w = World::new(d, RunMode::Play);
        w.side = Side::Server;
        rt.enter(w);
        rt.bind_globals().unwrap();
        for _ in 0..5 {
            rt.step(1.0 / 60.0);
        }
        let sources = |rt: &Runtime| {
            let w = rt.world_mut().unwrap();
            let d = w.d();
            d.dom.descendants().filter(|i| i.class == "TextSource").count()
        };
        assert_eq!(sources(&rt), 2, "RBXSystem and RBXGeneral sources for the player");
        rt.world_mut().unwrap().dm().dom.destroy(player);
        for _ in 0..5 {
            rt.step(1.0 / 60.0);
        }
        assert_eq!(sources(&rt), 0);
        let out = rt.leave().output;
        assert!(out.iter().all(|(l, _)| *l != Level::Error), "{out:?}");
    }
}
