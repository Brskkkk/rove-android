//! Members only Roblox's CoreScripts call (core_scripts.rs runs them from
//! Studio's data model patch): ScriptContext:AddCoreScriptLocal, the
//! DataModel's fast-flag and engine-feature queries,
//! UserInputService:GetPlatform, GuiService:GetNotificationTypeList, and
//! MessageBusService / LocalStorageService (services_core.luau). Each is in
//! the API dump with RobloxScriptSecurity (or LocalUserSecurity: GetFast*,
//! GetEngineFeature); the runtime's security check refuses game scripts
//! before these run.
//!
//! Flag values: rustudio has none of Roblox's served flag settings, so a
//! defined flag keeps the default its CoreScript gives (`DefineFastFlag(name,
//! default)`), and a flag nothing defined reads false / 0 / "" (estimate:
//! the engine's own C++ flags are unknown here). Engine features answer
//! false: they gate engine API newer than what rustudio has, and the
//! CoreScripts take their older path without them (estimate).

use std::collections::HashMap;

use mlua::{Function, Lua, MultiValue, ObjectLike, Table, Value};
use rbx_dom_weak::types::Ref;
use rbx_dom_weak::InstanceBuilder;

use crate::runtime::*;

/// Loads services_core.luau (MessageBusService, LocalStorageService) with
/// the services chunk's helpers, plus `new_object(class)`: a parentless
/// engine-made instance (MessageBusService:Subscribe's MessageBusConnection).
pub(super) fn install(lua: &Lua, rs: &Table) -> mlua::Result<()> {
    lua.set_app_data(TextState::default());
    rs.set(
        "new_object",
        lua.create_function(|lua, class: String| {
            let r = {
                let mut w = world(lua)?;
                let r = w.dm().dom.insert(Ref::none(), InstanceBuilder::new(class.as_str()).with_name(class.as_str()));
                w.orphans.insert(r);
                r
            };
            inst_value(lua, r)
        })?,
    )?;
    // The running thread's identity, and a call on a new thread at a given
    // identity: a StarterGui SetCore/GetCore handler runs as the CoreScript
    // that registered it (Roblox runs it in the CoreScript's context), not
    // as the game script calling SetCore — NewChat's CoreGuiChatConnections
    // handler asks GetEngineFeature, which a LocalScript's thread may not.
    rs.set("identity", lua.create_function(|lua, ()| Ok(security::current(lua)))?)?;
    rs.set(
        "call_as",
        lua.create_function(|lua, (ident, f, args): (u8, Function, MultiValue)| {
            let th = crate::runtime::domains::assets_cloud::scene::create_thread(lua, f)?;
            security::set_thread(&th, ident);
            th.resume::<MultiValue>(args)
        })?,
    )?;
    let m: Table = lua.load(include_str!("services_core.luau")).set_name("=rustudio.services.core").call(rs.clone())?;
    lua.set_named_registry_value("svc_core_impl", m)
}

/// SetResolutionScale's stored scale (no font-memory accounting backs
/// GetFontMemoryData here).
#[allow(dead_code)]
#[derive(Default)]
struct TextState { scale: f64 }

/// The fast flags defined in this DataModel (DefineFastFlag / Int / String).
#[derive(Default)]
pub(super) struct FastFlags(HashMap<String, Fast>);

#[derive(Clone)]
enum Fast {
    Flag(bool),
    Int(i64),
    Str(String),
}

fn name_arg(args: &MultiValue, method: &str) -> mlua::Result<String> {
    match arg(args, 1) {
        Value::String(s) => Ok(s.to_str()?.to_string()),
        _ => Err(rt_err(format!("{method}: Argument 1 missing or nil"))),
    }
}

fn one(lua: &Lua, f: Fast) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_iter([match f {
        Fast::Flag(b) => Value::Boolean(b),
        Fast::Int(i) => Value::Integer(i),
        Fast::Str(s) => Value::String(lua.create_string(s)?),
    }]))
}

fn is_http_flag_diagnostic_candidate(flag: &str) -> bool {
    if flag.is_empty() || flag.len() > 128 || !flag.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return false;
    }
    let lower = flag.to_ascii_lowercase();
    ["http", "retry", "timeout", "delay"].iter().any(|s| lower.contains(*s))
}

/// Opt-in, bounded diagnostics for missing HTTP-related flags. Flag *values*,
/// URLs and response bodies are never printed; invalid names are ignored.
fn log_missing_http_flag(method: &'static str, flag: &str) {
    if std::env::var_os("RUSTUDIO_HTTP_DEBUG").is_none() || !is_http_flag_diagnostic_candidate(flag) {
        return;
    }
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashSet<(&'static str, String)>>> = OnceLock::new();
    let Ok(mut seen) = SEEN.get_or_init(|| Mutex::new(HashSet::new())).lock() else { return };
    if seen.len() < 128 && seen.insert((method, flag.to_owned())) {
        eprintln!("[HTTP-FLAG-MISS] {method} {flag} (using fallback)");
    }
}

fn studio_fast_flag(flag: &str) -> Option<bool> {
    match flag {
        // RemoveHttpErrorLog2 deliberately NOT seeded: it switches
        // LuaApp's HTTP middleware (iNe.luau) from warn to debug for
        // every failure, which hid a failing omni-recommendation
        // behind the Home loader (the rejection is swallowed by
        // FetchHomePageData besides). The empty-200 attribution
        // noise it would silence is harmless; the visibility is not.
        // Measured live in Studio 0.747/0.748 (StudioAppSettings.json + StudioIxpSettings.json):
        // Chrome Unibar TopBar, ChatInputBarV2, BubbleChatConfiguration children, channel tabs,
        // SettingsHub Gallery tab, People grid view, and blue Resume button with focus nav.
        "EnableInGameMenuChrome"
        | "AddTopBarScrim"
        | "ExpChatNewInputBar4"
        | "SetUpBubbleChatConfigurationChildProperties"
        | "ExpChatAlignSystemMessageStyling"
        | "ExpChatChannelTabSizingUpdate2"
        | "ExpChatChannelTabRefactor2"
        | "ExpChatFixChannelTabsMidExperienceToggle"
        | "ExpChatUseChannelTabsStore6"
        // ChatInputBarV2: round custom send button, pill corners and truncation
        | "ExpChatInputBarV2CustomSendButton"
        | "ExpChatInputBarV2CornerAndTruncationFix"
        | "ExpChatPresetButtonOldInputBarV2"
        | "ExpChatPresetButtonGlobalTabFix"
        // SettingsHub: Gallery tab (Captures -> Gallery)
        | "IGMChangeCapturesToGallery"
        | "IGMChangeGalleryHeaderIcon"
        | "UpdateGalleryIcon"
        | "GalleryStopGap"
        | "EnableCapturesGalleryRetrievalCoreScript_v3"
        | "EnableCapturesGalleryRetrieval2"
        | "EnableSettingsHubUIDelegateRollout"
        | "EnableSystemScrimInSettingsHub"
        // SettingsHub: People tab grid/card layout
        | "RefactorPeoplePage9"
        | "AddPeoplePageCardLayout4"
        | "EnableSettingsHubCreateReactPage2"
        | "EnablePeoplePageButtonOnMount"
        | "NewPeoplePageIcons5"
        | "RenderPeoplePageOnTabSwitch"
        | "PeoplePageCardMenuUseVisibleProperty"
        | "FixPeoplePageCardTooltip"
        | "PeoplePagePostponeInitialRender"
        | "PeoplePageRemoveSkeletons"
        | "PeoplePageRemoveUseMemoElements"
        | "PeopleCardsEnableVirtualizedGrid"
        // SettingsHub: MenuButtons (blue Resume + focus navigation)
        | "RelocateMobileMenuButtons4"
        | "AddTraversalHistoryReactMenuButtons"
        | "MenuButtonsMountWithIEM"
        | "MenuButtonsCheckVisibilityBeforeMount"
        | "MenuButtonsCheckVisibilityBeforeMount2"
        | "MenuButtonsUseKeyImages"
        | "MenuButtonsDisconnectGamepadConnected"
        | "MenuButtonsReplaceUseEffect"
        | "MenuButtonsSkipAnimation"
        | "MenuButtonsIncreaseIconSize"
        | "RefactorMenuConfirmationButtons5"
        | "IEMFocusNavSupportNewButtons2"
        | "IEMFocusNavToButtons"
        | "IEMFocusNavPeoplePageToButtons"
        | "IEMTabFocusNav"
        // Built-in TerrainEditor: MaterialGrid forwards AutomaticSize/ScrollingDirection to its Grid pane.
        | "MaterialGridExtraProps2"
        // Studio 0.748 built-in plugin lazy startup flags (StudioAppSettings.json):
        // defer mounting React/Rodux trees until first user interaction via PluginLoaderBuilder.
        | "ImprovePluginSpeedPivotEditor"
        | "ImprovePluginSpeed_AssetManager"
        | "ImprovePluginSpeed_TagEditor"
        | "ImprovePluginSpeed_ManageCollaborators"
        | "FoundationLazyOverlayLoading"
        // Studio 0.748 GameSettings flags (StudioAppSettings.json + live Studio 0.748):
        // GameSettingsExperienceGuidelines is asserted by BrowserUtils.OpenExperienceQuestionnaire
        // (Additional Settings / CreatorHub page) and BasicInfoPage.Components.Guidelines.
        | "GameSettingsExperienceGuidelines"
        | "PruneGameSettings"
        | "RemoveGameSettingsMonetizationPage"
        | "RemoveGameSettingsPermissionsBanner"
        | "RemoveQuestionnaireFromGameSettings"
        | "EnableRestartServersRedirectInGameSettings"
        | "GameSettingsAddCreatorHubLinkToFooter"
        | "GameSettingsGameToExperience"
        | "GameSettingsEditableApiRemoveIdVerification"
        | "GameSettingsRenameOptions"
        | "EnableDeveloperAdsStatsApiMonetizationPageFix" => Some(true),
        "MenuButtonsUseGreyResumeButton"
        | "PeoplePageEnablePersonSignalStore" => Some(false),
        _ => None,
    }
}

fn studio_fast_int(flag: &str) -> Option<i64> {
    match flag {
        // Measured live in Studio 0.748 (StudioAppSettings.json):
        "RelocateMobileMenuButtonsVariant" => Some(2),
        // CoreScripts React work slice. Roblox ships 15 ms (live client and
        // Studio settings), but our Luau runs that much work slower, and at
        // 144 Hz a 15 ms slice drops frames when menus mount. Use React's
        // upstream 5 ms slice: same UI, the work spreads over more frames.
        "ReactSchedulerYieldInterval2" => Some(5),
        // Built-in Toolbox & TerrainEditor FastInt defaults (measured live in Studio 0.748:
        // returning 0 breaks Toolbox Essential section limit=0 / modulo-by-zero insert yielding,
        // and SmoothTerrainMaxCppRegion < selection volume forces TerrainEditor RegionTransform
        // out of LiveEdit into simpleMove, which pastes without clearing the source region):
        "ToolboxHomeViewInitialPageSize" => Some(30),
        "ToolboxAutocompleteDropdownSize" => Some(6),
        "ToolboxYieldInsertPerInstanceModulus" => Some(500),
        "ToolboxAssetDependencyGrantEventTimeout" => Some(5),
        "ToolboxMaxManualRetryAttempts" => Some(3),
        "SmoothTerrainMaxCppRegion" => Some(67_108_864),
        "SmoothTerrainMaxLuaRegion" => Some(4_194_304),
        "TerrainEditorMaxImportVolumeMegaVoxels" => Some(256),
        _ => None,
    }
}

fn studio_engine_feature(feature: &str) -> bool {
    matches!(
        feature,
        // Measured live in Studio 0.747/0.748
        "InGameChromeSignalAPI"
            | "EnablePerBubbleCustomization"
            | "EnableDisplayBubble"
            | "EnableChatInputBarConfigurationAutocompleteEnabled"
            | "EnableBubbleChatFromChatService"
            | "EnableTCSChatTranslation"
            | "DeviceSafeInsetsSupportLuaApp"
            | "GuiHidingApiSupport"
            | "CoreAttributes"
            | "AvatarChatServiceEnabled"
            | "LoadedFileServiceEnabled"
            | "LoadedFileServiceCompressSizeLimit"
            | "AddPeoplePageLayoutSettings"
            | "CoreScriptGalleryRetrieval"
    )
}

pub(super) fn get_global_flag(lua: &Lua, method: &str, flag: &str) -> mlua::Result<MultiValue> {
    let defined = super::state(lua)?.fast_flags.0.get(flag).cloned();
    if method == "GetFFlag" {
        let b = match defined {
            Some(Fast::Flag(b)) => b,
            _ => studio_fast_flag(flag).unwrap_or(false),
        };
        return Ok(MultiValue::from_iter([Value::Boolean(b)]));
    }
    let s = match defined {
        Some(Fast::Str(s)) => s,
        Some(Fast::Int(i)) => i.to_string(),
        Some(Fast::Flag(b)) => b.to_string(),
        None => if let Some(i) = studio_fast_int(flag) {
            i.to_string()
        } else {
            match flag {
                "InGameGlobalGuiInset" => "36".to_string(),
                "FriendRequestNotificationThrottle" => "5".to_string(),
                "NewDevConsoleMaxGraphCount" => "60".to_string(),
                "NewDevConsoleMaxLogCount" | "NewDevConsoleMaxHttpCount" => "500".to_string(),
                "StudioSearchWithoutInsertionTimeSeconds" => "60".to_string(),
                "FileMaxSizeBytes" => "20971520".to_string(),
                _ => {
                    log_missing_http_flag("GetFVariable", flag);
                    String::new()
                },
            }
        },
    };
    Ok(MultiValue::from_iter([Value::String(lua.create_string(s)?)]))
}

pub(super) fn call(lua: &Lua, owner: &str, name: &str, args: &MultiValue) -> mlua::Result<MultiValue> {
    if matches!(
        owner,
        "MessageBusService"
            | "MessageBusConnection"
            | "LocalStorageService"
            | "CookiesService"
            | "StarterGui"
            | "RunService"
            | "IXPService"
            | "MemStorageService"
            | "MemStorageConnection"
            | "RbxAnalyticsService"
            | "SessionService"
            | "ExperienceService"
            | "AppUpdateService"
            | "PolicyService"
            | "SafetyService"
            | "PermissionsService"
            | "UserGameSettings"
            | "ThirdPartyUserService"
            | "NotificationService"
            | "AppLifecycleObserverService"
            | "AdService"
            | "AchievementService"
            | "Animator"
            | "CaptureService"
            | "HttpService"
            | "HttpRequest"
            | "AvatarEditorService"
            | "GenericChallengeService"
            | "AvatarChatService"
            | "VideoCaptureService"
            | "CoreGui"
            | "EventIngestService"
            | "SocialService"
            | "GroupService"
            | "AvatarCreationService"
            | "MarketplaceService"
            | "PlayerScripts"
            | "TelemetryService"
            | "AudioFocusService"
            | "SoundService"
            | "MaterialService"
            | "ScriptProfilerService"
    ) {
        let m: Table = lua.named_registry_value("svc_core_impl")?;
        if let Ok(f) = m.get::<Function>(format!("{owner}.{name}")) {
            return f.call(args.clone());
        }
    }
    match name {
        "GetTextSize" => {
            let text = match arg(args, 1) {
                Value::String(s) => s.to_str()?.to_string(),
                _ => return Err(rt_err("GetTextSize: Argument 1 missing or nil")),
            };
            let size = match arg(args, 2) {
                Value::Integer(n) => n as f32,
                Value::Number(n) => n as f32,
                _ => return Err(rt_err("GetTextSize: Argument 2 missing or nil")),
            };
            let font_name = match arg(args, 3) {
                Value::UserData(u) => u.get::<String>("Name").unwrap_or_else(|_| "SourceSans".into()),
                Value::Table(t) => t.get::<String>("Name").unwrap_or_else(|_| "SourceSans".into()),
                Value::String(s) => s.to_str().map(|x| x.to_string()).unwrap_or_else(|_| "SourceSans".into()),
                _ => "SourceSans".into(),
            };
            let frame_w = match arg(args, 4) {
                Value::UserData(u) => u.get::<f64>("X").unwrap_or(0.0) as f32,
                Value::Table(t) => t.get::<f64>("X").unwrap_or(0.0) as f32,
                _ => 0.0,
            };
            let fk = crate::gui::legacy_face_key(&font_name);
            let [w, h] = crate::gui::measure_text_string(&text, size, &fk, frame_w, false);
            let v2_new: Function = lua.globals().get::<Table>("Vector2")?.get("new")?;
            Ok(MultiValue::from_iter([v2_new.call::<Value>((w as f64, h as f64))?]))
        }
        "GetTextBoundsAsync" => {
            let p = opt_inst(&arg(args, 1))
                .ok_or_else(|| rt_err("GetTextBoundsAsync: GetTextBoundsParams expected"))?;
            let (text, size, fk, width, rich) = {
                let w = world(lua)?;
                let d = w.d();
                let text = match d.prop(p, "Text") {
                    Some(rbx_dom_weak::types::Variant::String(s)) => s.clone(),
                    _ => String::new(),
                };
                let size = match d.prop(p, "Size") {
                    Some(rbx_dom_weak::types::Variant::Float32(n)) => n,
                    Some(rbx_dom_weak::types::Variant::Float64(n)) => n as f32,
                    Some(rbx_dom_weak::types::Variant::Int32(n)) => n as f32,
                    _ => 16.0,
                };
                let width = match d.prop(p, "Width") {
                    Some(rbx_dom_weak::types::Variant::Float32(n)) => n,
                    Some(rbx_dom_weak::types::Variant::Float64(n)) => n as f32,
                    Some(rbx_dom_weak::types::Variant::Int32(n)) => n as f32,
                    _ => 0.0,
                };
                let rich = matches!(d.prop(p, "RichText"), Some(rbx_dom_weak::types::Variant::Bool(true)));
                let fk = match d.prop(p, "Font") {
                    Some(rbx_dom_weak::types::Variant::Font(f)) => {
                        let wt = match f.weight {
                            rbx_dom_weak::types::FontWeight::Thin => 100,
                            rbx_dom_weak::types::FontWeight::ExtraLight => 200,
                            rbx_dom_weak::types::FontWeight::Light => 300,
                            rbx_dom_weak::types::FontWeight::Regular => 400,
                            rbx_dom_weak::types::FontWeight::Medium => 500,
                            rbx_dom_weak::types::FontWeight::SemiBold => 600,
                            rbx_dom_weak::types::FontWeight::Bold => 700,
                            rbx_dom_weak::types::FontWeight::ExtraBold => 800,
                            rbx_dom_weak::types::FontWeight::Heavy => 900,
                            _ => 400,
                        };
                        let italic = matches!(f.style, rbx_dom_weak::types::FontStyle::Italic);
                        crate::gui::normalize_face_key(&f.family, wt, italic)
                    }
                    _ => crate::gui::legacy_face_key("SourceSans"),
                };
                (text, size, fk, width, rich)
            };
            let [w, h] = crate::gui::measure_text_string(&text, size, &fk, width, rich);
            let v2_new: Function = lua.globals().get::<Table>("Vector2")?.get("new")?;
            Ok(MultiValue::from_iter([v2_new.call::<Value>((w as f64, h as f64))?]))
        }
        "GetTextSizeOffsetAsync" => Ok(MultiValue::from_iter([Value::Number(0.0)])),
        "GetFamilyInfoAsync" => {
            let raw = match arg(args, 1) {
                Value::String(s) => s.to_str()?.to_string(),
                v => crate::runtime::editable::content_of(&v)
                    .and_then(|c| c.as_uri().map(str::to_owned))
                    .ok_or_else(|| rt_err("GetFamilyInfoAsync: Argument 1 missing or nil"))?,
            };
            let base = raw.rsplit('/').next().unwrap_or("").split(['?', '#']).next().unwrap_or("");
            let named = base.strip_suffix(".json").unwrap_or(base);
            let family = if named.is_empty() { "Unknown".to_string() } else { named.to_string() };
            let t = lua.create_table()?;
            let faces = lua.create_table()?;
            let face = lua.create_table()?;
            face.set("Name", family.as_str())?;
            face.set("Weight", super::enum_val(lua, "FontWeight", 400)?)?;
            face.set("Style", super::enum_val(lua, "FontStyle", 0)?)?;
            faces.push(face)?;
            t.set("Name", family)?;
            t.set("Faces", faces)?;
            Ok(MultiValue::from_iter([Value::Table(t)]))
        }
        "GetFontMemoryData" => {
            security::check_method_identity(lua, "TextService", name)?;
            Ok(MultiValue::from_iter([Value::Table(lua.create_table()?)]))
        }
        "SetResolutionScale" => {
            security::check_method_identity(lua, "TextService", name)?;
            let scale = match arg(args, 1) {
                Value::Number(n) => n,
                Value::Integer(n) => n as f64,
                Value::Nil => return Err(rt_err("SetResolutionScale: Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to float", v.type_name()))),
            };
            if let Some(mut state) = lua.app_data_mut::<TextState>() {
                state.scale = scale;
            }
            Ok(MultiValue::new())
        }
        "OpenScreenshotsFolder" => Ok(MultiValue::new()),
        "GetMaxQualityLevel" => Ok(MultiValue::from_iter([Value::Integer(21)])),
        "AddCoreScriptLocal" => {
            let script = name_arg(args, name)?;
            let parent = opt_inst(&arg(args, 2)).unwrap_or(Ref::none());
            if start_core_script(lua, &script, parent)?.is_none() {
                return Err(rt_err(format!("AddCoreScriptLocal: no CoreScript named '{script}'")));
            }
            Ok(MultiValue::new())
        }
        "LoadLocalAsset" => {
            let uri = name_arg(args, name)?;
            let path = rustudio_core::assets::resolve(&uri, None)
                .ok_or_else(|| rt_err(format!("LoadLocalAsset: could not resolve '{uri}'")))?;
            let bytes = std::fs::read(&path).map_err(|e| rt_err(format!("LoadLocalAsset {uri}: {e}")))?;
            let mut dom = rustudio_core::doc::Document::decode(&bytes)
                .map_err(|e| rt_err(format!("LoadLocalAsset {uri}: {e}")))?;
            let first = dom
                .root()
                .children()
                .first()
                .copied()
                .ok_or_else(|| rt_err(format!("LoadLocalAsset {uri}: empty model")))?;
            let (r, holder) = {
                let mut w = world(lua)?;
                let holder = w.dm().dom.insert(Ref::none(), InstanceBuilder::new("Folder").with_name("_tmp_local_asset"));
                dom.transfer(first, &mut w.dm().dom, holder);
                w.orphans.insert(first);
                (first, holder)
            };
            set_parent(lua, r, Ref::none())?;
            if let Ok(mut w) = world(lua) {
                w.dm().dom.destroy(holder);
            }
            Ok(MultiValue::from_iter([inst_value(lua, r)?]))
        }
        "GetLocalFileContents" => {
            let uri = name_arg(args, name)?;
            let path = rustudio_core::assets::resolve(&uri, None)
                .ok_or_else(|| rt_err(format!("GetLocalFileContents: could not resolve '{uri}'")))?;
            let bytes = std::fs::read(&path).map_err(|e| rt_err(format!("GetLocalFileContents {uri}: {e}")))?;
            Ok(MultiValue::from_iter([Value::String(lua.create_string(bytes)?)]))
        }
        "DefineFastFlag" | "DefineFastInt" | "DefineFastString" => {
            let flag = name_arg(args, name)?;
            let default = match (name, arg(args, 2)) {
                ("DefineFastFlag", Value::Boolean(b)) => Fast::Flag(studio_fast_flag(&flag).unwrap_or(b)),
                ("DefineFastInt", Value::Integer(i)) => Fast::Int(studio_fast_int(&flag).unwrap_or(i)),
                ("DefineFastInt", Value::Number(n)) => Fast::Int(studio_fast_int(&flag).unwrap_or(n as i64)),
                ("DefineFastString", Value::String(s)) => Fast::Str(s.to_str()?.to_string()),
                _ => return Err(rt_err(format!("{name}: Argument 2 missing or nil"))),
            };
            let v = super::state(lua)?.fast_flags.0.entry(flag).or_insert(default).clone();
            one(lua, v)
        }
        "GetFastFlag" | "GetFastInt" | "GetFastString" => {
            let flag = name_arg(args, name)?;
            let defined = super::state(lua)?.fast_flags.0.get(&flag).cloned();
            let v = match (name, defined) {
                ("GetFastFlag", Some(v @ Fast::Flag(_)))
                | ("GetFastInt", Some(v @ Fast::Int(_)))
                | ("GetFastString", Some(v @ Fast::Str(_))) => v,
                ("GetFastFlag", _) => Fast::Flag(studio_fast_flag(&flag).unwrap_or(false)),
                ("GetFastInt", _) => Fast::Int(studio_fast_int(&flag).unwrap_or_else(|| {
                    log_missing_http_flag("GetFastInt", &flag);
                    0
                })),
                _ => Fast::Str(String::new()),
            };
            one(lua, v)
        }
        // A flag's served version: rustudio serves none.
        "SetFlagVersion" => {
            name_arg(args, name)?;
            Ok(MultiValue::new())
        }
        // No Roblox play session behind a local Play (estimate: empty).
        "GetPlaySessionId" => Ok(MultiValue::from_iter([Value::String(lua.create_string("")?)])),
        // Studio's client answers the platform Studio runs on; rustudio
        // answers Windows off macOS, the platform whose Studio it follows
        // elsewhere (estimate). A phone answers Android, as Roblox's app
        // does: the CoreScripts pick their touch form (the developer
        // console fills the screen, DevConsoleMaster's `platformConversion`,
        // instead of a window whose title bar only a mouse button drags)
        // and games their mobile UI.
        // RUSTUDIO_PLATFORM=Android (a Platform name or value) answers that
        // instead, to try a game's or the CoreScripts' touch form elsewhere.
        "GetPlatform" => {
            let platform = std::env::var("RUSTUDIO_PLATFORM")
                .ok()
                .and_then(|v| {
                    let v = v.trim();
                    v.parse::<u32>().ok().or_else(|| rustudio_core::doc::enum_item_by_name("Platform", v).map(|(_, n)| n))
                })
                .unwrap_or(if cfg!(target_os = "android") {
                    3
                } else if cfg!(target_os = "macos") {
                    1
                } else {
                    0
                });
            Ok(MultiValue::from_iter([super::enum_val(lua, "Platform", platform)?]))
        }
        // The app's notification types by name. Only the two Roblox's own
        // test double (Modules/TestHelpers/MockGuiService.lua) lists are known.
        "GetNotificationTypeList" => {
            let t = lua.create_table()?;
            t.set("NATIVE_EXIT", 35)?;
            t.set("RESTART_APP", 41)?;
            Ok(MultiValue::from_iter([Value::Table(t)]))
        }
        // RobloxScriptSecurity (CoreGui scaling settings). The dump
        // records no return shape: typed-empty table (the stub
        // convention) rather than "not a valid member" if called.
        "GetUIScaleOptions" => Ok(MultiValue::from_iter([Value::Table(lua.create_table()?) ])),
        // "GetEngineFeature"
        _ => {
            let feat = name_arg(args, name)?;
            Ok(MultiValue::from_iter([Value::Boolean(studio_engine_feature(&feat))]))
        }
    }
}

#[cfg(test)]
mod internal_http_tests {
    use mlua::{Lua, Table};

    #[test]
    fn http_flag_diagnostic_filters_unrelated_or_unsafe_names() {
        use super::is_http_flag_diagnostic_candidate as candidate;
        assert!(candidate("LuaAppHttpRetryDelay"));
        assert!(candidate("NetworkTIMEOUT"));
        assert!(!candidate("InGameGlobalGuiInset"));
        assert!(!candidate("Http?token=secret"));
        assert!(!candidate(&format!("Http{}", "x".repeat(125))));
    }

    #[test]
    fn request_internal_exposes_elapsed_seconds_on_all_completion_paths() {
        let lua = Lua::new();
        lua.load(r#"
            now = 10
            os = { clock = function() return now end, time = function() return 0 end }
            Enum = { HttpError = { OK = 'ok', InvalidUrl = 'invalid', ConnectFail = 'fail' } }
            local deferred = {}
            task = {
                defer = function(f) table.insert(deferred, f) end,
                spawn = function(f) f() end,
                wait = function() now += 0.25 end,
            }
            function flush() for _, f in deferred do f() end; table.clear(deferred) end
            mode = 'success'
            rs = {
                new_object = function() return {} end,
                http_internal_start = function()
                    if mode == 'start_failure' then return nil, 'start failed' end
                    return 1
                end,
                http_poll = function()
                    if mode == 'failure' then return false, 'connect failed' end
                    if mode == 'status_failure' then return true, 503, '', {}, '{}' end
                    return true, 200, 'OK', {}, '{}'
                end,
            }
        "#).exec().unwrap();
        let rs: Table = lua.globals().get("rs").unwrap();
        let module: Table = lua.load(include_str!("services_core.luau")).call(rs).unwrap();
        lua.globals().set("core", module).unwrap();
        lua.load(r#"
            local function request(url)
                return core['HttpService.RequestInternal'](nil, {Url = url})
            end
            local function run(url, expected_ok)
                local result
                core['HttpRequest.Start'](request(url), function(ok, response)
                    assert(ok == expected_ok)
                    result = response
                end)
                flush()
                assert(result and type(result.RoundTripTime) == 'number')
                assert(result.RoundTripTime >= 0)
                local stats = result.Stats
                assert(type(stats) == 'table' and stats.WasRequestRetried == false)
                assert(stats.RoundTripTime == result.RoundTripTime)
                for _, field in {
                    'DurationInQueue', 'DurationNameLookup', 'DurationConnect',
                    'DurationSSLHandshake', 'DurationMakeRequest', 'DurationReceiveResponse',
                } do
                    assert(type(stats[field]) == 'number' and stats[field] >= 0)
                end
                -- Recent CorePackages reads Stats; older wrappers read the
                -- top-level value. Both convert seconds to milliseconds.
                assert(type(stats.RoundTripTime * 1000) == 'number')
                assert(type(result.RoundTripTime * 1000) == 'number')
                return result
            end
            local first = run('https://example.com', true)
            assert(first.Stats.RoundTripTime == 0.25)
            first.Stats.DurationConnect = 123
            assert(run('https://example.com', true).Stats.DurationConnect == 0)
            mode = 'status_failure'
            assert(run('https://example.com', true).StatusCode == 503)
            mode = 'failure'
            assert(run('https://example.com', false).HttpError == 'fail')
            mode = 'start_failure'
            assert(run('https://example.com', false).HttpError == 'fail')
            assert(run(nil, false).HttpError == 'invalid')
            local cancelled = request(nil)
            local called = false
            core['HttpRequest.Start'](cancelled, function() called = true end)
            core['HttpRequest.Cancel'](cancelled)
            flush()
            assert(not called)
        "#).exec().unwrap();
    }
}
