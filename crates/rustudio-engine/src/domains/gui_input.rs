//! Engine API domain: gui_input (GUI objects, input services, the new input
//! action system, styles, haptics / VR / gamepad). Hook contract in mod.rs.
//!
//! Most behaviour is Luau (gui_input.luau, loaded by `install`): its
//! methods are reached through `call` by "BaseClass.Method", its computed
//! properties through `prop_get` by "Class.Prop". Rust here: the glue, the
//! property store for classes rbx-reflection doesn't know (UIBlur,
//! ParticleEmitter2D, …), Path2D's curve maths and Path2DControlPoint.
//!
//! Studio's answers where there's no device (measured in an offline Studio
//! in an offline Studio, 2026-11-07; checks/parity/gui_input.md): no VR (identity
//! CFrames, VREnabled false), no accelerometer / gyroscope (warnings and an
//! empty InputObject), no touch (Touch* events exist and never fire), no
//! on-screen keyboard (0, 0), haptics as Studio's desktop (gamepad motors
//! Large / Small on connected pads), notifications "not yet enabled".

#![allow(clippy::too_many_arguments)]

use mlua::{Function, Lua, MultiValue, Table, Value};
use rbx_dom_weak::types::{Ref, Variant, VariantType};

use crate::ltypes::*;
use crate::runtime::*;
use rustc_hash::FxHashSet;
use rustudio_core::doc::{Document, Mark, Marks};

#[derive(Default)]
struct GuiDestroyed(Vec<Ref>);

pub(crate) fn note_destroyed(lua: &Lua, refs: impl IntoIterator<Item = Ref>) {
    if let Some(mut pending) = lua.app_data_mut::<GuiDestroyed>() {
        pending.0.extend(refs);
    }
    lua.remove_app_data::<EditStepCache>();
}

/// Runs the prompt publication removal before `Destroy` disconnects the
/// prompt's own handlers. The boolean says whether any hold/hidden fire was
/// queued, so the runtime can flush immediate handlers before teardown.
pub(crate) fn remove_destroyed_prompts(lua: &Lua, refs: &[Ref]) -> mlua::Result<bool> {
    let prompts = {
        let w = world(lua)?;
        refs.iter()
            .copied()
            .filter(|r| w.d().class_of(*r).as_deref() == Some("ProximityPrompt"))
            .collect::<Vec<_>>()
    };
    if prompts.is_empty() {
        return Ok(false);
    }
    let m: Table = module(lua)?;
    let remove: Function = m.get("prune_prompt_publication")?;
    let dead = lua.create_table()?;
    for r in prompts {
        dead.push(inst_value(lua, r)?)?;
    }
    remove.call(dead)
}

fn style_walk(d: &Document, root: Ref, seeds: Option<Vec<Ref>>) -> Vec<Ref> {
    fn blocked(class: &str) -> bool {
        matches!(class, "CorePackages" | "ModuleScript" | "LocalScript" | "Script" | "LocalizationTable")
    }

    let mut stack: Vec<_> = match seeds {
        None => vec![root],
        Some(seeds) if root.is_some() && seeds.iter().any(|&seed| seed != root && d.is_ancestor(seed, root)) => vec![root],
        Some(seeds) => seeds.into_iter().filter(|&seed| {
            if root.is_none() {
                return true;
            }
            let mut r = seed;
            while let Some(inst) = d.dom.get_by_ref(r) {
                if blocked(&inst.class) {
                    return false;
                }
                if r == root {
                    return true;
                }
                r = inst.parent();
            }
            false
        }).collect(),
    };
    let mut seen = FxHashSet::default();
    let mut out = Vec::new();
    while let Some(r) = stack.pop() {
        if !seen.insert(r) {
            continue;
        }
        let Some(inst) = d.dom.get_by_ref(r) else { continue };
        let cls = inst.class.as_str();
        if blocked(cls) {
            continue;
        }
        if rustudio_core::doc::is_a(cls, "GuiBase2d") || rustudio_core::doc::is_a(cls, "UIBase") {
            out.push(r);
        }
        stack.extend(inst.children().iter().rev().copied());
    }
    out
}

/// Inputs to the Luau tool tracker. Recheck its expensive instance API reads
/// only when their dependencies change, not on every client frame. The full
/// ordered child lists matter: FindFirstChildOfClass returns the first Tool,
/// and nil object properties can fall back to a same-named child.
struct ToolWatch {
    doc_id: u64,
    revision: u64,
    tree_revision: u64,
    root: Ref,
    players: Option<Ref>,
    player: Option<Ref>,
    character: Option<Ref>,
    local_player_prop: Option<Variant>,
    character_prop: Option<Variant>,
    local_player_child: Option<Ref>,
    character_child: Option<Ref>,
    root_children: Option<Vec<Ref>>,
    players_children: Option<Vec<Ref>>,
    player_children: Option<Vec<Ref>>,
    character_children: Option<Vec<Ref>>,
}

impl ToolWatch {
    fn children(d: &rustudio_core::doc::Document, r: Option<Ref>) -> Option<Vec<Ref>> {
        r.and_then(|r| d.dom.get_by_ref(r)).map(|i| i.children().to_vec())
    }

    fn named_child(d: &rustudio_core::doc::Document, parent: Option<Ref>, name: &str) -> Option<Ref> {
        d.find_child_named(parent?, name)
    }

    fn capture(d: &rustudio_core::doc::Document, player: Option<Ref>, character: Option<Ref>) -> Self {
        let root = d.dom.root_ref();
        let players = d.find_child(root, "Players");
        Self {
            doc_id: d.id,
            revision: d.revision,
            tree_revision: d.tree_revision,
            root,
            players,
            player,
            character,
            local_player_prop: players.and_then(|r| d.prop(r, "LocalPlayer")),
            character_prop: player.and_then(|r| d.prop(r, "Character")),
            local_player_child: Self::named_child(d, players, "LocalPlayer"),
            character_child: Self::named_child(d, player, "Character"),
            root_children: Self::children(d, Some(root)),
            players_children: Self::children(d, players),
            player_children: Self::children(d, player),
            character_children: Self::children(d, character),
        }
    }

    fn changed(&mut self, d: &rustudio_core::doc::Document) -> bool {
        if d.id != self.doc_id { return true; }
        if d.revision == self.revision { return false; }
        let same_children = |r: Option<Ref>, expected: &Option<Vec<Ref>>| {
            r.and_then(|r| d.dom.get_by_ref(r)).map(|i| i.children()) == expected.as_deref()
        };
        let tree_changed = d.tree_revision != self.tree_revision && (
            d.dom.root_ref() != self.root
                || !same_children(Some(self.root), &self.root_children)
                || !same_children(self.players, &self.players_children)
                || !same_children(self.player, &self.player_children)
                || !same_children(self.character, &self.character_children)
                || Self::named_child(d, self.players, "LocalPlayer") != self.local_player_child
                || Self::named_child(d, self.player, "Character") != self.character_child
        );
        if tree_changed
            || self.players.and_then(|r| d.prop(r, "LocalPlayer")) != self.local_player_prop
            || self.player.and_then(|r| d.prop(r, "Character")) != self.character_prop
        {
            return true;
        }
        self.revision = d.revision;
        self.tree_revision = d.tree_revision;
        false
    }
}

#[path = "gui_input_path2d.rs"]
mod path2d;


/// (method, base class), each one a function in gui_input.luau keyed
/// "Base.Method" (Path2D's are Rust, in gui_input_path2d.rs).
pub const METHODS: &[(&str, &str)] = &[
    // GuiService
    ("AddSelectionParent", "GuiService"),
    ("AddSelectionTuple", "GuiService"),
    ("RemoveSelectionGroup", "GuiService"),
    ("CloseInspectMenu", "GuiService"),
    ("DismissNotification", "GuiService"),
    ("SendNotification", "GuiService"),
    ("GetGameplayPausedNotificationEnabled", "GuiService"),
    ("SetGameplayPausedNotificationEnabled", "GuiService"),
    ("GetInsetArea", "GuiService"),
    ("InspectPlayerFromHumanoidDescription", "GuiService"),
    ("InspectPlayerFromUserId", "GuiService"),
    ("Select", "GuiService"),
    ("SetEmotesMenuOpen", "GuiService"),
    ("SetInspectMenuEnabled", "GuiService"),
    ("GetResolutionScale", "GuiService"),
    ("GetSafeZoneOffsets", "GuiService"),
    ("GetHardwareSafeViewport", "GuiService"),
    ("SetTopbarInset", "GuiService"),
    ("SetGlobalGuiInset", "GuiService"),
    ("SetMenuIsOpen", "GuiService"),
    ("GetErrorMessage", "GuiService"),
    ("GetErrorCode", "GuiService"),
    ("GetErrorType", "GuiService"),
    ("BroadcastNotification", "GuiService"),
    ("AddCenterDialog", "GuiService"),
    ("RemoveCenterDialog", "GuiService"),
    ("IsMemoryTrackerEnabled", "GuiService"),
    ("GetAutoUIScaleHundredths", "GuiService"),
    ("GetEffectiveUIScaleHundredths", "GuiService"),
    ("GetRawScreenScale", "GuiService"),
    ("GetScreenResolution", "GuiService"),
    ("GetBrickCount", "GuiService"),
    ("GetUiMessage", "GuiService"),
    ("GetErrorDetails", "GuiService"),
    ("GetGuiIsVisible", "GuiService"),
    ("ClearError", "GuiService"),
    ("CloseStatsBasedOnInputString", "GuiService"),
    ("ShowStatsBasedOnInputString", "GuiService"),
    ("ForceTenFootInterface", "GuiService"),
    ("AddKey", "GuiService"),
    ("RemoveKey", "GuiService"),
    ("AddSpecialKey", "GuiService"),
    ("RemoveSpecialKey", "GuiService"),
    ("SetHardwareSafeAreaInsets", "GuiService"),
    ("SetPurchasePromptIsShown", "GuiService"),
    ("SetSafeZoneOffsets", "GuiService"),
    ("SetUIScaleMultiplier", "GuiService"),
    ("SetUiMessage", "GuiService"),
    ("ToggleFullscreen", "GuiService"),
    ("ToggleGuiIsVisibleForCaptures", "GuiService"),
    ("ToggleGuiIsVisibleIfAllowed", "GuiService"),
    ("OnNotificationDisplayed", "GuiService"),
    ("OnNotificationInteraction", "GuiService"),
    ("OpenBrowserWindow", "GuiService"),
    ("OpenNativeOverlay", "GuiService"),
    ("SendUIOcclusionMetricsForQueryRegion", "GuiService"),
    ("InspectPlayerFromUserIdWithCtx", "GuiService"),
    // UserInputService
    ("CreateVirtualInput", "UserInputService"),
    ("CreateVirtualInputForPluginGuiId", "UserInputService"),
    ("GetDeviceAcceleration", "UserInputService"),
    ("GetMouseButtonsPressed", "UserInputService"),
    ("GetUserCFrame", "UserInputService"),
    ("RecenterUserHeadCFrame", "UserInputService"),
    ("SetNavigationGamepad", "UserInputService"),
    ("GetFocusedTextBox", "UserInputService"),
    // VirtualInput (also its non-Instance form from CreateVirtualInput)
    ("SendKey", "VirtualInput"),
    ("SendMouseButton", "VirtualInput"),
    ("SendMouseDelta", "VirtualInput"),
    ("SendMousePosition", "VirtualInput"),
    ("SendPointerAction", "VirtualInput"),
    ("SendTextInput", "VirtualInput"),
    // ContextActionService
    ("BindActionToInputTypes", "ContextActionService"),
    ("GetCurrentLocalToolIcon", "ContextActionService"),
    ("BindCoreAction", "ContextActionService"),
    ("BindCoreActionAtPriority", "ContextActionService"),
    ("UnbindCoreAction", "ContextActionService"),
    ("GetBoundCoreActionInfo", "ContextActionService"),
    ("GetAllBoundCoreActionInfo", "ContextActionService"),
    // LayerCollector / PlayerGui
    ("GetGuiObjectsAtPosition", "LayerCollector"),
    ("GetGuiObjectsAtPosition", "BasePlayerGui"),
    ("GetGuiObjectsInCircle", "LayerCollector"),
    ("GetGuiObjectsInCircle", "BasePlayerGui"),
    ("GetLayoutNodeTree", "LayerCollector"),
    ("GetTopbarTransparency", "PlayerGui"),
    ("SetTopbarTransparency", "PlayerGui"),
    // TextBox
    ("CaptureFocus", "TextBox"),
    ("IsFocused", "TextBox"),
    ("ReleaseFocus", "TextBox"),
    // ScrollingFrame
    ("GetScrollVelocity", "ScrollingFrame"),
    ("ResetScrollVelocity", "ScrollingFrame"),
    // Layouts
    ("JumpTo", "UIPageLayout"),
    ("JumpToIndex", "UIPageLayout"),
    ("Next", "UIPageLayout"),
    ("Previous", "UIPageLayout"),
    ("ApplyLayout", "UIGridStyleLayout"),
    ("SetCustomSortFunction", "UIGridStyleLayout"),
    // UIDragDetector
    ("AddConstraintFunction", "UIDragDetector"),
    ("GetReferencePosition", "UIDragDetector"),
    ("GetReferenceRotation", "UIDragDetector"),
    ("SetDragStyleFunction", "UIDragDetector"),
    // Styles
    ("GetDefaultPropertyTransition", "StyleRule"),
    ("GetProperties", "StyleRule"),
    ("GetProperty", "StyleRule"),
    ("GetPropertyTransitions", "StyleRule"),
    ("SetDefaultPropertyTransition", "StyleRule"),
    ("SetProperties", "StyleRule"),
    ("SetProperty", "StyleRule"),
    ("SetPropertyTransition", "StyleRule"),
    ("SetPropertyTransitions", "StyleRule"),
    ("GetPropertiesResolved", "StyleRule"),
    ("GetPropertyResolved", "StyleRule"),
    ("GetDerives", "StyleSheet"),
    ("SetDerives", "StyleSheet"),
    ("GetCondition", "StyleQuery"),
    ("GetConditions", "StyleQuery"),
    ("SetCondition", "StyleQuery"),
    ("SetConditions", "StyleQuery"),
    // StylingService info APIs (computed in gui_input.luau)
    ("GetAppliedStyles", "StylingService"),
    ("GetStyleInfo", "StylingService"),
    ("GetStyleSheetInfo", "StylingService"),
    ("GetStyleSheetDerivesChain", "StylingService"),
    ("UpdateUnitTestOnly", "StylingService"),
    ("GetStyleRules", "StyleBase"),
    ("InsertStyleRule", "StyleBase"),
    ("SetStyleRules", "StyleBase"),
    // ParticleEmitter2D
    ("Clear", "ParticleEmitter2D"),
    ("Emit", "ParticleEmitter2D"),
    // Path2D (Rust)
    ("GetBoundingRect", "Path2D"),
    ("GetControlPoint", "Path2D"),
    ("GetControlPoints", "Path2D"),
    ("GetLength", "Path2D"),
    ("GetMaxControlPoints", "Path2D"),
    ("GetPositionOnCurve", "Path2D"),
    ("GetPositionOnCurveArcLength", "Path2D"),
    ("GetTangentOnCurve", "Path2D"),
    ("GetTangentOnCurveArcLength", "Path2D"),
    ("InsertControlPoint", "Path2D"),
    ("RemoveControlPoint", "Path2D"),
    ("SetControlPoints", "Path2D"),
    ("UpdateControlPoint", "Path2D"),
    // Input actions
    ("Fire", "InputAction"),
    ("GetState", "InputAction"),
    ("Fire", "InputBinding"),
    // Gamepad / haptics / VR
    ("DisableGamepadCursor", "GamepadService"),
    ("EnableGamepadCursor", "GamepadService"),
    ("AutoSelectGui", "GamepadService"),
    ("GetGamepadCursorPosition", "GamepadService"),
    ("SetGamepadCursorPosition", "GamepadService"),
    ("GetMotor", "HapticService"),
    ("IsMotorSupported", "HapticService"),
    ("IsVibrationSupported", "HapticService"),
    ("SetMotor", "HapticService"),
    ("Play", "HapticEffect"),
    ("SetWaveformKeys", "HapticEffect"),
    ("Stop", "HapticEffect"),
    ("GetTouchpadMode", "VRService"),
    ("SetTouchpadMode", "VRService"),
    ("IsVRAppBuild", "VRService"),
    ("IsMaquettes", "VRService"),
    // ProximityPrompt / Dialog / TextGenerator
    ("InputHoldBegin", "ProximityPrompt"),
    ("InputHoldEnd", "ProximityPrompt"),
    ("GetCurrentPlayers", "Dialog"),
];

/// The touch buttons of ContextActionService without the CoreScripts
/// (`touch_buttons_ui`, run by gui_input.luau).
const LUAU_TOUCH_BUTTONS: &str = include_str!("context_action_touch.luau");

/// Built-in default ProximityPrompt BillboardGui renderer (`prompt_ui`, run by
/// gui_input.luau) used whenever Studio's `CoreScripts/ProximityPrompt.lua` is
/// unavailable or as a guard fallback when CoreScripts' prompt UI did not render.
const LUAU_PROMPT_UI: &str = include_str!("proximity_prompt_ui.luau");

/// Yielding methods, written in gui_input.luau (put in `__rs_lua_methods`).
pub const LUA_METHODS: &[(&str, &str)] = &[
    ("GenerateTextAsync", "TextGenerator"),
    ("CaptureSnapshotAsync", "ViewportFrame"),
];

/// Events this domain fires (the rest of its classes' events were already
/// known to runtime_ext.rs; gui_input.luau fires many of those too).
pub const EVENTS: &[(&str, &str)] = &[
    ("GamepadThumbstick1Changed", "GamepadService"),
    ("DeviceAccelerationChanged", "UserInputService"),
    ("DeviceGravityChanged", "UserInputService"),
    ("TouchDrag", "UserInputService"),
    ("UserCFrameChanged", "UserInputService"),
    ("LocalToolEquipped", "ContextActionService"),
    ("LocalToolUnequipped", "ContextActionService"),
    // The touch-button CoreScript's feed (ContextActionTouch, run by
    // StarterScript on a touch screen): library.luau fires these from
    // BindAction / UnbindAction / SetTitle…, GetButton asks with the last.
    ("BoundActionAdded", "ContextActionService"),
    ("BoundActionRemoved", "ContextActionService"),
    ("BoundActionChanged", "ContextActionService"),
    ("GetActionButtonEvent", "ContextActionService"),
    ("SafeZoneOffsetsChanged", "GuiService"),
    ("ErrorMessageChanged", "GuiService"),
    ("NativeClose", "GuiService"),
    ("CoreGuiRenderOverflowed", "GuiService"),
    ("BrowserWindowClosed", "GuiService"),
    ("CloseInspectMenuRequest", "GuiService"),
    ("EmotesMenuOpenChanged", "GuiService"),
    ("GuiVisibilityChangedSignal", "GuiService"),
    ("InspectMenuEnabledChangedSignal", "GuiService"),
    ("InspectPlayerFromHumanoidDescriptionRequest", "GuiService"),
    ("InspectPlayerFromUserIdWithCtxRequest", "GuiService"),
    ("KeyPressed", "GuiService"),
    ("NetworkPausedEnabledChanged", "GuiService"),
    ("PurchasePromptShown", "GuiService"),
    ("ScrollStateChanged", "GuiService"),
    ("ShowLeaveConfirmation", "GuiService"),
    ("SpecialKeyPressed", "GuiService"),
    ("UiMessageChanged", "GuiService"),
    ("Open9SliceEditor", "GuiService"),
    ("OpenStyleEditor", "GuiService"),
    ("LaserPointerTriggered", "VRService"),
    ("DragBegin", "GuiObject"),
    ("DragStopped", "GuiObject"),
    ("TouchLongPress", "GuiObject"),
    ("TouchPan", "GuiObject"),
    ("TouchPinch", "GuiObject"),
    ("TouchRotate", "GuiObject"),
    ("TouchSwipe", "GuiObject"),
    ("SelectionChanged", "GuiBase2d"),
    ("TopbarTransparencyChangedSignal", "PlayerGui"),
    ("PageEnter", "UIPageLayout"),
    ("PageLeave", "UIPageLayout"),
    ("Stopped", "UIPageLayout"),
    ("DragStart", "UIDragDetector"),
    ("DragContinue", "UIDragDetector"),
    ("DragEnd", "UIDragDetector"),
    ("StyleRulesChanged", "StyleBase"),
    ("StyleRulePropertyChanged", "StyleRule"),
    ("StyledPropertiesChanged", "Instance"),
    ("ControlPointChanged", "Path2D"),
    ("Pressed", "InputAction"),
    ("Released", "InputAction"),
    ("StateChanged", "InputAction"),
    ("Ended", "HapticEffect"),
    ("TouchpadModeChanged", "VRService"),
    ("IndicatorShown", "ProximityPrompt"),
    ("IndicatorHidden", "ProximityPrompt"),
    ("PromptShown", "ProximityPromptService"),
    ("PromptHidden", "ProximityPromptService"),
    ("PromptTriggered", "ProximityPromptService"),
    ("PromptTriggerEnded", "ProximityPromptService"),
    ("PromptButtonHoldBegan", "ProximityPromptService"),
    ("PromptButtonHoldEnded", "ProximityPromptService"),
    ("IndicatorShown", "ProximityPromptService"),
    ("IndicatorHidden", "ProximityPromptService"),
    ("DialogChoiceSelected", "Dialog"),
    ("MouseButton1Down", "HandleAdornment"),
    ("MouseButton1Up", "HandleAdornment"),
    ("MouseEnter", "HandleAdornment"),
    ("MouseLeave", "HandleAdornment"),
    ("MouseButton1Down", "HandlesBase"),
    ("MouseButton1Up", "HandlesBase"),
    ("MouseDrag", "HandlesBase"),
    ("MouseEnter", "HandlesBase"),
    ("MouseLeave", "HandlesBase"),
];

/// Properties of classes rbx-reflection doesn't know, kept in the DOM (so
/// saved and replicated like any other): class, name, type, enum, Studio's
/// default (a Luau expression; measured, the API dump's are placeholders).
const STORED: &[(&str, &str, VariantType, &str, &str)] = &[
    ("UserInputService", "OverrideMouseIconBehavior", VariantType::Enum, "OverrideMouseIconBehavior", "Enum.OverrideMouseIconBehavior.None"),
    ("ScreenGui", "OnTopOfCoreBlur", VariantType::Bool, "", "false"),
    ("ScreenGui", "IgnoresTitleBarReservation", VariantType::Bool, "", "false"),
    ("UIBlur", "Color", VariantType::Color3, "", "Color3.new(1, 1, 1)"),
    ("UIBlur", "Enabled", VariantType::Bool, "", "true"),
    ("UIBlur", "Strength", VariantType::Enum, "UIBlurStrength", "Enum.UIBlurStrength.Heavy"),
    ("UIBlur", "Transparency", VariantType::Float32, "", "0"),
    ("UIDragDetector", "Selectable", VariantType::Bool, "", "true"),
    ("InputBinding", "Deadzone", VariantType::NumberRange, "", "NumberRange.new(0.1, 1)"),
    ("ParticleEmitter2D", "Acceleration", VariantType::Vector2, "", "Vector2.zero"),
    ("ParticleEmitter2D", "Blend", VariantType::Float32, "", "0"),
    ("ParticleEmitter2D", "Brightness", VariantType::Float32, "", "1"),
    ("ParticleEmitter2D", "Color", VariantType::ColorSequence, "", "ColorSequence.new(Color3.new(1, 1, 1))"),
    ("ParticleEmitter2D", "Drag", VariantType::Float32, "", "0"),
    ("ParticleEmitter2D", "EmissionAngle", VariantType::Float32, "", "0"),
    ("ParticleEmitter2D", "EmissionMode", VariantType::Enum, "ParticleEmitter2DEmissionMode", "Enum.ParticleEmitter2DEmissionMode.BoundingBox"),
    ("ParticleEmitter2D", "EmissionOffset", VariantType::Vector2, "", "Vector2.zero"),
    ("ParticleEmitter2D", "EmissionSpread", VariantType::Vector2, "", "Vector2.zero"),
    ("ParticleEmitter2D", "Enabled", VariantType::Bool, "", "true"),
    ("ParticleEmitter2D", "FlipbookBlendFrames", VariantType::Bool, "", "true"),
    ("ParticleEmitter2D", "FlipbookFramerate", VariantType::NumberRange, "", "NumberRange.new(1)"),
    ("ParticleEmitter2D", "FlipbookLayout", VariantType::Enum, "ParticleFlipbookLayout", "Enum.ParticleFlipbookLayout.None"),
    ("ParticleEmitter2D", "FlipbookMode", VariantType::Enum, "ParticleFlipbookMode", "Enum.ParticleFlipbookMode.Loop"),
    ("ParticleEmitter2D", "FlipbookSizeX", VariantType::Int32, "", "1"),
    ("ParticleEmitter2D", "FlipbookSizeY", VariantType::Int32, "", "1"),
    ("ParticleEmitter2D", "FlipbookStartRandom", VariantType::Bool, "", "false"),
    ("ParticleEmitter2D", "Lifetime", VariantType::NumberRange, "", "NumberRange.new(5, 10)"),
    ("ParticleEmitter2D", "LightEmission", VariantType::Float32, "", "0"),
    ("ParticleEmitter2D", "LockedToParent", VariantType::Bool, "", "false"),
    ("ParticleEmitter2D", "Rate", VariantType::Float32, "", "20"),
    ("ParticleEmitter2D", "RotSpeed", VariantType::NumberRange, "", "NumberRange.new(0)"),
    ("ParticleEmitter2D", "Rotation", VariantType::NumberRange, "", "NumberRange.new(0)"),
    ("ParticleEmitter2D", "Size", VariantType::NumberSequence, "", "NumberSequence.new(32)"),
    ("ParticleEmitter2D", "Speed", VariantType::NumberRange, "", "NumberRange.new(64)"),
    ("ParticleEmitter2D", "SpreadAngle", VariantType::Float32, "", "0"),
    ("ParticleEmitter2D", "Squash", VariantType::NumberSequence, "", "NumberSequence.new(0)"),
    ("ParticleEmitter2D", "TextureContent", VariantType::Content, "", "Content.fromUri(\"rbxasset://textures/particles/sparkles_main.dds\")"),
    ("ParticleEmitter2D", "TimeScale", VariantType::Float32, "", "1"),
    ("ParticleEmitter2D", "Transparency", VariantType::NumberSequence, "", "NumberSequence.new(0)"),
    ("ParticleEmitter2D", "ZIndex", VariantType::Int32, "", "1"),
];

fn stored(class: &str, key: &str) -> Option<&'static (&'static str, &'static str, VariantType, &'static str, &'static str)> {
    STORED.iter().find(|s| s.1 == key && rustudio_core::doc::is_a(class, s.0))
}

/// Computed properties answered by gui_input.luau's `get["Class.Prop"]`
/// (class matched with IsA).
const LUA_PROPS: &[(&str, &str)] = &[
    ("GuiService", "CoreGuiNavigationEnabled"),
    ("GuiService", "SendCoreUiNotification"),
    ("GuiService", "PreferredTextSize"),
    ("GuiService", "PreferredTransparency"),
    ("GuiService", "ReducedMotionEnabled"),
    ("GuiService", "TopbarInset"),
    ("GuiService", "ViewportDisplaySize"),
    ("GuiService", "SelectedCoreObject"),
    ("GuiService", "CoreGuiFolder"),
    ("GuiService", "CoreEffectFolder"),
    ("GuiService", "DisplayScalingMode"),
    ("GuiService", "ViewportSizeInMM"),
    ("GuiService", "IsWindows"),
    ("UserInputService", "UserHeadCFrame"),
    ("GuiObject", "GuiState"),
    ("GuiObject", "InputSink"),
    ("GuiObject", "Transparency"),
    ("BillboardGui", "CurrentDistance"),
    ("PlayerGui", "CurrentScreenOrientation"),
    ("CoreGui", "Version"),
    ("TextBox", "ContentText"),
    ("TextBox", "CursorPosition"),
    ("TextBox", "SelectionStart"),
    ("TextBox", "OpenTypeFeaturesError"),
    ("TextBox", "TextFits"),
    ("TextButton", "ContentText"),
    ("TextButton", "LocalizedText"),
    ("TextButton", "OpenTypeFeaturesError"),
    ("TextButton", "TextFits"),
    ("TextLabel", "ContentText"),
    ("TextLabel", "LocalizedText"),
    ("TextLabel", "OpenTypeFeaturesError"),
    ("TextLabel", "TextFits"),
    ("ImageButton", "IsLoaded"),
    ("ImageLabel", "IsLoaded"),
    ("ScrollingFrame", "AbsoluteCanvasSize"),
    ("ScrollingFrame", "AbsoluteWindowSize"),
    ("UIPageLayout", "CurrentPage"),
    ("UIGridLayout", "AbsoluteCellCount"),
    ("UIGridLayout", "AbsoluteCellSize"),
    ("StyleRule", "SelectorError"),
    ("StyleQuery", "IsActive"),
    ("InputAction", "PreferredBinding"),
    ("InputActionLabel", "ResolvedText"),
    ("InputActionLabel", "ResolvedImageContent"),
    ("VRService", "GuiInputUserCFrame"),
    ("VRService", "VRDeviceAvailable"),
    ("VRService", "VRDeviceName"),
    ("VRService", "VRSessionState"),
    ("VRService", "DidPointerHit"),
    ("VRService", "LaserDistance"),
    ("VRService", "PointerHitCFrame"),
    ("VRService", "QuestDisplayRefreshRate"),
    ("VRService", "QuestASWState"),
    ("VRService", "LaserPointer"),
    ("VRService", "PresentationMode"),
    ("Dialog", "InUse"),
    ("GuiService", "MenuIsOpen"),
];

fn lua_prop(class: &str, key: &str) -> Option<&'static str> {
    LUA_PROPS
        .iter()
        .find(|(c, k)| *k == key && rustudio_core::doc::is_a(class, c))
        .map(|(c, _)| *c)
}

/// Writes gui_input.luau acts on ("Class.Prop" in its `set` table).
const LUA_WRITES: &[(&str, &str)] = &[
    ("TextBox", "CursorPosition"),
    ("TextBox", "SelectionStart"),
    ("GuiService", "SelectedObject"),
    ("GuiService", "SelectedCoreObject"),
    ("GuiService", "CoreGuiNavigationEnabled"),
    ("GuiService", "SendCoreUiNotification"),
    ("GuiObject", "InputSink"),
    ("GuiObject", "Interactable"),
    ("GuiObject", "Transparency"),
    ("VRService", "GuiInputUserCFrame"),
    ("Dialog", "InUse"),
    ("InputAction", "Type"),
    ("InputAction", "Enabled"),
    ("InputContext", "Enabled"),
];

fn lua_write(class: &str, key: &str) -> Option<&'static str> {
    LUA_WRITES
        .iter()
        .find(|(c, k)| *k == key && rustudio_core::doc::is_a(class, c))
        .map(|(c, _)| *c)
}

/// A non-Instance engine Object (typeof "Object": VirtualInput), its
/// methods from a Lua table.
struct LObject {
    class: String,
    methods: Table,
}

impl mlua::UserData for LObject {
    fn add_fields<F: mlua::UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Object");
    }

    fn add_methods<M: mlua::UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(mlua::MetaMethod::Index, |_, this, key: String| {
            if key == "ClassName" {
                return Ok(Value::String(this.methods.raw_get::<mlua::String>("__class")?));
            }
            let f: Value = this.methods.raw_get(key.as_str())?;
            if f.is_nil() || key.starts_with("__") {
                return Err(rt_err(format!("{key} is not a valid member of {}", this.class)));
            }
            Ok(f)
        });
        m.add_meta_method(mlua::MetaMethod::NewIndex, |_, this, (k, _): (String, Value)| {
            Err::<(), _>(rt_err(format!("{k} is not a valid member of {}", this.class)))
        });
        m.add_meta_method(mlua::MetaMethod::ToString, |_, this, ()| Ok(this.class.clone()));
    }
}

fn module(lua: &Lua) -> mlua::Result<Table> {
    lua.named_registry_value::<Table>("rs_gui_input")
}

fn class_of(lua: &Lua, r: Ref) -> mlua::Result<String> {
    Ok(world(lua)?
        .d()
        .class_of(r)
        .map(|c| c.to_string())
        .unwrap_or_default())
}

pub fn call(lua: &Lua, name: &str, this: Ref, args: &MultiValue) -> Option<mlua::Result<MultiValue>> {
    if !METHODS.iter().any(|(m, _)| *m == name) {
        return None;
    }
    let class = match class_of(lua, this) {
        Ok(c) => c,
        Err(e) => return Some(Err(e)),
    };
    let base = METHODS
        .iter()
        .find(|(m, b)| *m == name && rustudio_core::doc::is_a(&class, b))
        .map(|(_, b)| *b)?;
    if base == "Path2D" {
        return Some(path2d::call(lua, name, this, args));
    }
    lua.remove_app_data::<EditStepCache>();
    Some((|| {
        let m: Table = module(lua)?.get("methods")?;
        let f: Function = m.get(format!("{base}.{name}"))?;
        f.call::<MultiValue>(args.clone())
    })())
}

pub fn prop_get(lua: &Lua, r: Ref, class: &str, key: &str) -> mlua::Result<Option<Value>> {
    if let Some(s) = stored(class, key) {
        let v = world(lua)?.d().prop(r, key);
        return Ok(Some(match v {
            Some(v) => variant_to_lua(lua, &v, (!s.3.is_empty()).then_some(s.3))?,
            None => default_of(lua, s.4)?,
        }));
    }
    if class == "ScrollingFrame" && matches!(key, "AbsoluteCanvasSize" | "AbsoluteWindowSize") {
        return crate::runtime::ext::scrolling_prop(lua, r, key).map(Some);
    }
    if let Some(base) = lua_prop(class, key) {
        let get: Table = module(lua)?.get("get")?;
        let f: Function = get.get(format!("{base}.{key}"))?;
        return Ok(Some(f.call::<Value>((inst_value(lua, r)?, key))?));
    }
    Ok(None)
}

fn default_of(lua: &Lua, expr: &str) -> mlua::Result<Value> {
    let cache: Table = module(lua)?.get("defaults")?;
    let v: Value = cache.get(expr)?;
    if !v.is_nil() {
        return Ok(v);
    }
    let v: Value = lua.load(format!("return {expr}")).set_name("=gui_input.default").eval()?;
    cache.set(expr, v.clone())?;
    Ok(v)
}

pub fn newindex(lua: &Lua, r: Ref, class: &str, key: &str, value: &Value) -> mlua::Result<bool> {
    if let Some(s) = stored(class, key) {
        let existing = world(lua)?.d().prop(r, key);
        let en = (!s.3.is_empty()).then_some(s.3);
        let v = lua_to_variant(key, value, s.2, en, existing.as_ref())?;
        store_prop(lua, r, key, v)?;
        lua.remove_app_data::<EditStepCache>();
        return Ok(true);
    }
    if let Some(base) = lua_write(class, key) {
        let set: Table = module(lua)?.get("set")?;
        let f: Function = set.get(format!("{base}.{key}"))?;
        // true: the Luau stored it itself; false: store it as usual too.
        let done: bool = f.call((inst_value(lua, r)?, key, value.clone()))?;
        lua.remove_app_data::<EditStepCache>();
        return Ok(done);
    }
    Ok(false)
}

pub fn write_acts(class: &str, key: &str) -> bool {
    stored(class, key).is_some() || lua_write(class, key).is_some()
}

/// The library's InputObject maker, for Rust callers.
/// Every GuiObject drawn at (x, y) in GUI coordinates (AbsolutePosition's)
/// in `guis` (LayerCollectors, top-most first), top-most first: ZIndexBehavior's
/// order inside each, clipped by ClipsDescendants and ScrollingFrames. Boxes
/// are AbsolutePosition / AbsoluteSize as a script reads them (abs_now).
fn objects_at(w: &mut World, guis: &[Ref], x: f32, y: f32) -> Vec<Ref> {
    use rustudio_core::doc::is_a;
    fn class(w: &World, r: Ref) -> Option<&str> {
        w.d().dom.get_by_ref(r).map(|i| i.class.as_str())
    }
    fn boolp(w: &World, r: Ref, name: &str, default: bool) -> bool {
        match w.d().prop(r, name) {
            Some(Variant::Bool(b)) => b,
            _ => default,
        }
    }
    fn zindex(w: &World, r: Ref) -> i64 {
        match w.d().prop(r, "ZIndex") {
            Some(Variant::Int32(z)) => z as i64,
            Some(Variant::Int64(z)) => z,
            _ => 1,
        }
    }
    // GuiObject children, a Folder's taken in its place.
    fn kids(w: &World, p: Ref, out: &mut Vec<Ref>) {
        let Some(i) = w.d().dom.get_by_ref(p) else { return };
        for &c in i.children() {
            match class(w, c) {
                Some(k) if is_a(k, "GuiObject") => out.push(c),
                Some(k) if is_a(k, "Folder") => kids(w, c, out),
                _ => {}
            }
        }
    }
    let (x, y) = (x as f64, y as f64);
    let inside = |w: &mut World, o: Ref| {
        let b = crate::runtime::ext::abs_now(w, o);
        let (px, py, sx, sy) = (b.pos[0] as f64, b.pos[1] as f64, b.size[0] as f64, b.size[1] as f64);
        if b.rot.abs() > 1e-3 {
            let cx = px + sx * 0.5;
            let cy = py + sy * 0.5;
            let rad = -(b.rot as f64).to_radians();
            let (sn, cs) = rad.sin_cos();
            let dx = x - cx;
            let dy = y - cy;
            let lx = cs * dx - sn * dy;
            let ly = sn * dx + cs * dy;
            lx >= -sx * 0.5 && ly >= -sy * 0.5 && lx < sx * 0.5 && ly < sy * 0.5
        } else {
            x >= px && y >= py && x < px + sx && y < py + sy
        }
    };
    // One walk in draw order (ZIndex then child order: among siblings, or
    // across the whole GUI for a Global ScreenGui). An invisible object's
    // subtree is never drawn, so it isn't walked. `clip_ok`: every GuiObject
    // above (up to the first non-GuiObject: a Folder ends the climb) that
    // clips (ClipsDescendants, ScrollingFrame) holds the point.
    struct Walk<'a> {
        global: bool,
        all: Vec<(Ref, i64, usize)>,
        inside: &'a dyn Fn(&mut World, Ref) -> bool,
    }
    fn walk(w: &mut World, st: &mut Walk, p: Ref, p_gui: bool, clip_ok: bool) {
        let mut list = Vec::new();
        {
            let w = &*w;
            kids(w, p, &mut list);
        }
        // Children reached through a Folder have it as their parent: the climb stops there.
        let mut keyed: Vec<(i64, usize, Ref, bool)> = list
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                let direct = w.d().dom.get_by_ref(c).is_some_and(|k| k.parent() == p);
                (zindex(w, c), i, c, direct)
            })
            .collect();
        if !st.global {
            keyed.sort_unstable_by_key(|e| (e.0, e.1));
        }
        let mine = p_gui && clip_ok && {
            let clips = class(w, p).is_some_and(|k| is_a(k, "ScrollingFrame")) || boolp(w, p, "ClipsDescendants", false);
            let rotated = clips && crate::runtime::ext::abs_now(w, p).rot.abs() > 1e-3;
            !clips || rotated || (st.inside)(w, p)
        };
        for (z, _, c, direct) in keyed {
            if !boolp(w, c, "Visible", true) {
                continue;
            }
            let ok = if direct { if p_gui { mine } else { true } } else { true };
            let seq = st.all.len();
            st.all.push((if ok { c } else { Ref::none() }, z, seq));
            walk(w, st, c, true, ok);
        }
    }
    let mut res = Vec::new();
    for &g in guis {
        let global = class(w, g) == Some("ScreenGui")
            && matches!(w.d().prop(g, "ZIndexBehavior"), Some(Variant::Enum(e)) if e.to_u32() == 0);
        // (every object's climb ends at this LayerCollector: drawn while it's Enabled)
        if !boolp(w, g, "Enabled", true) {
            continue;
        }
        let mut st = Walk { global, all: Vec::new(), inside: &inside };
        walk(w, &mut st, g, false, true);
        let mut all = st.all;
        if global {
            all.sort_unstable_by_key(|e| (e.1, e.2));
        }
        let mut here = Vec::new();
        for (o, _, _) in all {
            if !o.is_none() && inside(w, o) {
                here.push(o);
            }
        }
        res.extend(here.into_iter().rev());
    }
    res
}

fn input_object(lua: &Lua, fields: Table) -> mlua::Result<Value> {
    let f: Function = lua.globals().get("__rs_new_input_object")?;
    f.call(fields)
}

type PromptCell = [i32; 3];
type PromptRefs = rustc_hash::FxHashSet<Ref>;

struct PromptEntry {
    cell: Option<PromptCell>,
    ancestry: Vec<Ref>,
    pos: glam::Vec3,
    max_dist: f32,
    max_indicator_dist: f32,
    enabled: bool,
}

#[derive(Default)]
struct PromptGrid {
    doc_id: u64,
    workspace: Option<Ref>,
    entries: rustc_hash::FxHashMap<Ref, PromptEntry>,
    dependents: rustc_hash::FxHashMap<Ref, PromptRefs>,
    cells: rustc_hash::FxHashMap<PromptCell, PromptRefs>,
    fallback: PromptRefs,
    /// The cell the candidates were last taken in.
    last_cell: Option<PromptCell>,
    /// Cached candidates for `last_cell`. When `!changed && last_cell == cell`:
    /// - if empty, there are genuinely zero nearby prompts in this 3×3×3 cell
    ///   neighborhood and the Lua selection can skip entirely;
    /// - if non-empty, we filter these cached cell candidates in Rust by
    ///   `Enabled` and exact `MaxActivationDistance` without re-walking the
    ///   spatial grid or entering Luau for out-of-range prompts.
    last_candidates: Vec<Ref>,
    /// Last set of prompts that passed the Rust-side range/enabled pre-filter,
    /// so entering or leaving either range within the same 32-stud cell
    /// always signals a change to Luau selection. The two category lists are
    /// needed as well as the union: moving from activation range to
    /// indicator-only range must invalidate the cached Luau records even
    /// though the union of candidates did not change.
    last_in_range: Vec<Ref>,
    last_activation: Vec<Ref>,
    last_indicators: Vec<Ref>,
}

/// The native range pre-filter's three views of the same candidates. Luau
/// needs the union to evaluate both properties, while the category lists let
/// the cache distinguish activation from indicator-only eligibility.
struct PromptRanges {
    all: Vec<Ref>,
    activation: Vec<Ref>,
    indicators: Vec<Ref>,
}

impl PromptGrid {
    fn cell(pos: glam::Vec3) -> PromptCell {
        (pos / rustudio_core::mech::PROMPT_CELL_STUDS)
            .floor()
            .to_array()
            .map(|axis| axis as i32)
    }

    fn refresh(&mut self, d: &rustudio_core::doc::Document, ws: Ref, r: Ref) {
        use rustudio_core::{attachment, doc::is_a};

        if let Some(entry) = self.entries.remove(&r) {
            for ancestor in entry.ancestry {
                if let std::collections::hash_map::Entry::Occupied(mut e) = self.dependents.entry(ancestor) {
                    e.get_mut().remove(&r);
                    if e.get().is_empty() { e.remove(); }
                }
            }
            if let Some(cell) = entry.cell {
                if let std::collections::hash_map::Entry::Occupied(mut e) = self.cells.entry(cell) {
                    e.get_mut().remove(&r);
                    if e.get().is_empty() { e.remove(); }
                }
            } else {
                self.fallback.remove(&r);
            }
        }

        let Some(prompt) = d.dom.get_by_ref(r) else { return };
        if prompt.class != "ProximityPrompt" { return }
        let holder = prompt.parent();
        let Some(parent) = d.dom.get_by_ref(holder) else { return };
        let mut ancestry = vec![r];
        let pos = if is_a(&parent.class, "BasePart") {
            attachment::local(d, holder, false).pos
        } else if is_a(&parent.class, "Attachment") {
            attachment::world(d, holder, false).unwrap_or_else(|| attachment::local(d, holder, false)).pos
        } else if is_a(&parent.class, "Model") {
            let primary = match d.prop(holder, "PrimaryPart") {
                Some(Variant::Ref(part)) if part.is_some() => Some(part),
                _ => None,
            };
            ancestry.extend(primary);
            if !primary.is_some_and(|p| matches!(d.prop(p, "CFrame"), Some(Variant::CFrame(_))))
                && !matches!(parent.properties.get(&rbx_dom_weak::ustr("WorldPivotData")), Some(Variant::OptionalCFrame(Some(_))))
            {
                ancestry.extend(d.dom.descendants_of(holder).skip(1).map(|i| i.referent()));
            }
            document_model_pivot(d, holder).pos
        } else {
            return;
        };
        let mut ancestor = holder;
        while ancestor != ws {
            let Some(inst) = d.dom.get_by_ref(ancestor) else { return };
            ancestry.push(ancestor);
            ancestor = inst.parent();
        }
        let range = rustudio_render::scene::f32_of(d.prop(r, "MaxActivationDistance"));
        let max_dist = range.unwrap_or(10.0);
        let indicator_range = rustudio_render::scene::f32_of(d.prop(r, "MaxIndicatorDistance"));
        let max_indicator_dist = indicator_range.unwrap_or(0.0);
        let enabled = !matches!(d.prop(r, "Enabled"), Some(Variant::Bool(false)));
        // Cell membership must cover the larger of the two ranges. Otherwise
        // an indicator-only prompt can be assigned to a cell that `nearby`
        // never visits when the character moves.
        let max_range = max_dist.max(max_indicator_dist);
        let cell = (pos.is_finite() && max_range <= rustudio_core::mech::PROMPT_CELL_STUDS)
            .then(|| Self::cell(pos));
        if let Some(cell) = cell {
            self.cells.entry(cell).or_default().insert(r);
        } else {
            self.fallback.insert(r);
        }
        for &ancestor in &ancestry {
            self.dependents.entry(ancestor).or_default().insert(r);
        }
        self.entries.insert(
            r,
            PromptEntry {
                cell,
                ancestry,
                pos,
                max_dist,
                max_indicator_dist,
                enabled,
            },
        );
    }

    /// Brings the grid up to date with the document's prompt-relevant marks.
    ///
    /// A live frame brings thousands of marks (every streamed part's `CFrame`
    /// and every effect's creation), so which path this takes decides the
    /// step's cost, and the counters say it rather than leaving the report to
    /// guess: `prompt_grid_rebuilds` counts frames that re-walked every
    /// instance in the Workspace (`prompt_grid_scanned` the instances that
    /// took), a normal frame walks only the marked subtrees
    /// (`prompt_grid_marks` the marks it walked, `prompt_grid_dirty` the
    /// prompts that had to be re-read). Without them a 19 ms
    /// `input_prompt_select` over forty tracked prompts is indistinguishable
    /// from a 19 ms rebuild of a 34 000-instance world.
    /// Returns whether the candidates could differ from the previous call's:
    /// `false` means no prompt-relevant mark touched a prompt this frame and
    /// no rebuild happened, so the selection reading them again would get the
    /// same answer.
    fn sync(&mut self, d: &mut rustudio_core::doc::Document, workspace: Option<Ref>) -> bool {
        use rustudio_core::doc::{Mark, Marks, Reader};
        let _sync = rustudio_core::bench::scope("prompt_grid_sync");

        let workspace = workspace.filter(|&ws| {
            d.dom.get_by_ref(ws).is_some_and(|i| i.parent() == d.dom.root_ref())
        });
        let marks = d.marks_for(Reader::Prompts);
        if self.doc_id != d.id || self.workspace != workspace || matches!(marks, Marks::All) {
            let _rebuild = rustudio_core::bench::scope("prompt_grid_rebuild");
            rustudio_core::bench::add("prompt_grid_rebuilds", 1.0, 1);
            *self = Self { doc_id: d.id, workspace, ..Self::default() };
            if let Some(ws) = workspace {
                let (mut scanned, mut found) = (0u64, 0u64);
                for prompt in d.dom.descendants_of(ws) {
                    scanned += 1;
                    if prompt.class == "ProximityPrompt" {
                        found += 1;
                        self.refresh(d, ws, prompt.referent());
                    }
                }
                rustudio_core::bench::add("prompt_grid_scanned", scanned as f64, 1);
                rustudio_core::bench::add("prompt_grid_found", found as f64, 1);
            }
            return true;
        }
        let (Some(ws), Marks::Some(marks)) = (workspace, marks) else { return true };
        rustudio_core::bench::add("prompt_grid_marks", marks.len() as f64, 1);
        let mut dirty = PromptRefs::default();
        let mut visited = PromptRefs::default();
        for mark in marks {
            match mark {
                Mark::Tree(r) => {
                    if let Some(prompts) = self.dependents.get(&r) {
                        dirty.extend(prompts);
                    }
                    let mut parent = d.dom.get_by_ref(r).map(|i| i.parent());
                    while let Some(inst) = parent.and_then(|p| d.dom.get_by_ref(p)) {
                        let ancestor = inst.referent();
                        if ancestor == ws { break; }
                        if rustudio_core::doc::is_a(&inst.class, "Model") {
                            if let Some(prompts) = self.dependents.get(&ancestor) {
                                dirty.extend(prompts.iter().copied().filter(|p| {
                                    d.dom.get_by_ref(*p).is_some_and(|i| i.parent() == ancestor)
                                }));
                            }
                        }
                        parent = Some(inst.parent());
                    }
                    // A childless instance's subtree is itself. Every instance
                    // a subtree is made of is marked separately (tree marks are
                    // not filtered), so walking `descendants_of` for a streamed
                    // part, an Attachment, a ParticleEmitter or a bullet hole
                    // re-visits one instance through an iterator that walks a
                    // whole subtree — the common case in a live world, and the
                    // one a burst of effects makes thousands of times a frame.
                    if d.dom.get_by_ref(r).is_some_and(|i| i.children().is_empty()) {
                        if d.class_of(r).as_deref() == Some("ProximityPrompt") && d.is_ancestor(ws, r) {
                            dirty.insert(r);
                        }
                        continue;
                    }
                    if !visited.contains(&r) && (r == ws || d.is_ancestor(ws, r)) {
                        for inst in d.dom.descendants_of(r) {
                            visited.insert(inst.referent());
                            if inst.class == "ProximityPrompt" { dirty.insert(inst.referent()); }
                        }
                    }
                }
                Mark::Prop(r, _) => {
                    if !self.dependents.is_empty() {
                        if let Some(prompts) = self.dependents.get(&r) {
                            dirty.extend(prompts);
                        }
                    }
                }
            }
        }
        let changed = !dirty.is_empty();
        rustudio_core::bench::add("prompt_grid_dirty", dirty.len() as f64, 1);
        for r in dirty { self.refresh(d, ws, r); }
        changed
    }

    fn nearby(&self, origin: glam::Vec3) -> Vec<Ref> {
        let _near = rustudio_core::bench::scope("prompt_grid_nearby");
        if !origin.is_finite() { return Vec::new() }
        let [x, y, z] = Self::cell(origin);
        let mut out: Vec<_> = self.fallback.iter().copied().collect();
        for cx in x.saturating_sub(1)..=x.saturating_add(1) {
            for cy in y.saturating_sub(1)..=y.saturating_add(1) {
                for cz in z.saturating_sub(1)..=z.saturating_add(1) {
                    if let Some(prompts) = self.cells.get(&[cx, cy, cz]) {
                        out.extend(prompts);
                    }
                }
            }
        }
        // How many candidates the loop in `select_prompts` then filters: the
        // per-prompt cost of `input_prompt_select` is this count times the
        // property reads, so it belongs beside the grid's own timings.
        rustudio_core::bench::add("prompt_grid_candidates", out.len() as f64, 1);
        out
    }

    /// Filters cell-neighborhood candidates in Rust by `Enabled` and the two
    /// Roblox range checks. Activation uses the reference's strict `<` test;
    /// an indicator uses `<=`. The union is what Luau receives, while the
    /// category lists make range transitions visible to its cache.
    fn filter_ranges(&self, candidates: &[Ref], origin: glam::Vec3) -> PromptRanges {
        let mut ranges = PromptRanges {
            all: Vec::new(),
            activation: Vec::new(),
            indicators: Vec::new(),
        };
        if !origin.is_finite() || candidates.is_empty() {
            return ranges;
        }
        for &r in candidates {
            let Some(e) = self.entries.get(&r) else { continue };
            if !e.enabled || !e.pos.is_finite() {
                continue;
            }
            let distance_squared = (e.pos - origin).length_squared();
            let in_activation = e.max_dist > 0.0
                && distance_squared < e.max_dist * e.max_dist;
            let in_indicator = e.max_indicator_dist > 0.0
                && distance_squared <= e.max_indicator_dist * e.max_indicator_dist;
            if in_activation || in_indicator {
                ranges.all.push(r);
            }
            if in_activation {
                ranges.activation.push(r);
            }
            if in_indicator {
                ranges.indicators.push(r);
            }
        }
        ranges
    }
}

pub fn install(lua: &Lua) -> mlua::Result<()> {
    lua.set_app_data(GuiDestroyed::default());
    path2d::install(lua)?;
    let g = lua.create_table()?;
    g.set("diagnostics_enabled", !cfg!(feature = "public-release"))?;
    // fire(inst, name, ...): queue an event the way the engine does.
    g.set(
        "fire",
        lua.create_function(|lua, args: MultiValue| {
            let mut it = args.into_iter();
            let r = it.next().as_ref().and_then(opt_inst).ok_or_else(|| rt_err("fire: Instance expected"))?;
            let name = match it.next() {
                Some(Value::String(s)) => s.to_str()?.to_string(),
                _ => return Err(rt_err("fire: event name expected")),
            };
            world(lua)?.fire(r, &name, it.collect());
            Ok(())
        })?,
    )?;
    // Studio's error / warning lines (Output) without throwing.
    g.set(
        "log",
        lua.create_function(|lua, (level, msg): (String, String)| {
            let lv = match level.as_str() {
                "error" => rustudio_core::log::Level::Error,
                "warn" => rustudio_core::log::Level::Warn,
                _ => rustudio_core::log::Level::Info,
            };
            world(lua)?.output.push((lv, msg));
            Ok(())
        })?,
    )?;
    // The GUI module keeps its DataModel and Workspace across frames.
    // Refresh the Lua references only when those instances change.
    let cached_roots = std::cell::Cell::new(None::<(u64, u64, Ref, Option<Ref>)>);
    g.set(
        "world_roots",
        lua.create_function(move |lua, ()| {
            let previous = cached_roots.get();
            let (doc_id, revision, root, workspace) = {
                let w = world(lua)?;
                let d = w.d();
                if previous.is_some_and(|(id, rev, _, _)| id == d.id && rev == d.tree_revision) {
                    return Ok((Value::Nil, Value::Nil));
                }
                let root = d.dom.root_ref();
                let workspace = d.workspace();
                (d.id, d.tree_revision, root, workspace)
            };
            let old = previous.filter(|(id, _, _, _)| *id == doc_id);
            let game = if old.is_none_or(|(_, _, prev, _)| root != prev) {
                inst_value(lua, root)?
            } else {
                Value::Nil
            };
            let workspace_value = match workspace {
                Some(ws) if old.is_none_or(|(_, _, _, prev)| Some(ws) != prev) => inst_value(lua, ws)?,
                _ => Value::Nil,
            };
            cached_roots.set(Some((doc_id, revision, root, workspace)));
            Ok((game, workspace_value))
        })?,
    )?;
    // The first tool lookup still uses the ordinary Luau API. Afterwards the
    // watch compares just its dependencies against the document revisions;
    // irrelevant animation/property updates need no Lua instance lookups.
    let tool_watch = std::rc::Rc::new(std::cell::RefCell::new(None::<ToolWatch>));
    let checked_watch = tool_watch.clone();
    g.set(
        "tool_watch_changed",
        lua.create_function(move |lua, ()| {
            let _scope = rustudio_core::bench::scope("input_tools_watch");
            let w = world(lua)?;
            Ok(checked_watch.borrow_mut().as_mut().is_none_or(|watch| watch.changed(w.d())))
        })?,
    )?;
    g.set(
        "tool_watch_remember",
        lua.create_function(move |lua, (player, character): (Value, Value)| {
            let w = world(lua)?;
            *tool_watch.borrow_mut() = Some(ToolWatch::capture(w.d(), opt_inst(&player), opt_inst(&character)));
            Ok(())
        })?,
    )?;
    // class_signals({classes}): (added, removing) signals on game for the
    // instances of those classes only (runtime::class_signals).
    g.set(
        "class_signals",
        lua.create_function(|lua, classes: Vec<String>| crate::runtime::class_signals(lua, classes))?,
    )?;
    g.set(
        "is_client",
        // (the edit DataModel's plugins see the edit viewport as a client
        // does its view: src/plugin_host/widgets_ui.rs feeds its input)
        lua.create_function(|lua, ()| Ok(world(lua).is_ok_and(|w| w.side == Side::Client || w.mode == RunMode::Edit)))?,
    )?;
    g.set(
        "is_edit",
        lua.create_function(|lua, ()| Ok(world(lua).is_ok_and(|w| w.mode == RunMode::Edit)))?,
    )?;
    g.set(
        "topbar_inset",
        lua.create_function(|lua, ()| {
            let w = world(lua)?;
            Ok(w.topbar_inset(w.input.view_size[0]))
        })?,
    )?;
    // The host window's hardware safe-area insets (left, top, right, bottom
    // in viewport points) and physical size in mm: the app shell feeds both
    // (Android cutout / DisplayMetrics; zeros on a desktop).
    g.set(
        "device_safe",
        lua.create_function(|_, ()| {
            let s = crate::gui::device_safe_insets();
            Ok((s[0], s[1], s[2], s[3]))
        })?,
    )?;
    g.set(
        "set_device_safe",
        lua.create_function(|_, (l, t, r, b): (f32, f32, f32, f32)| {
            crate::gui::set_device_safe_insets([l, t, r, b]);
            Ok(())
        })?,
    )?;
    g.set(
        "viewport_mm",
        lua.create_function(|_, ()| {
            let s = crate::gui::viewport_mm();
            Ok((s[0], s[1]))
        })?,
    )?;
    g.set(
        "resolution_scale",
        lua.create_function(|_, ()| Ok(crate::gui::resolution_scale()))?,
    )?;
    // Whether the instance's class owns this property descriptor (the 0.751
    // StyleRule cascade checks the descriptor and silently skips the rest;
    // probing every instance raised a member error per TextLabel).
    g.set(
        "class_has_prop",
        lua.create_function(|lua, (inst, name): (Value, String)| {
            let Some(r) = opt_inst(&inst) else { return Ok(false) };
            if matches!(name.as_str(), "Parent" | "Name" | "ClassName") {
                return Ok(true);
            }
            let w = world(lua)?;
            let d = w.d();
            let Some(class) = d.class_of(r) else { return Ok(false) };
            Ok(crate::runtime::prop_desc(class.as_str(), &name).is_some())
        })?,
    )?;
    g.set(
        "set_topbar_inset",
        lua.create_function(|lua, rect: LRect| {
            let mut w = world(lua)?;
            if w.topbar_inset == Some(rect) {
                return Ok(false);
            }
            w.topbar_inset = Some(rect);
            w.abs_all = true;
            Ok(true)
        })?,
    )?;
    // Fast, conservative guard for the per-frame 3D adornment ray tests.
    // World records the first HandleAdornment / HandlesBase mouse-event
    // connection (or waiter); until then no script can observe those hits.
    g.set(
        "adorn_events_seen",
        lua.create_function(|lua, ()| Ok(world(lua)?.adorn_events_seen()))?,
    )?;
    // A handle adornment is under the mouse or held: the edit viewport's
    // selection tools leave the press to it (Studio's priority).
    g.set(
        "set_adorn_hot",
        lua.create_function(|_, (on, handles): (bool, Option<bool>)| {
            let mut s = crate::gui::share();
            s.adorn_hot = on;
            s.adorn_handles = on && handles.unwrap_or(false);
            Ok(())
        })?,
    )?;
    g.set(
        "playing",
        lua.create_function(|lua, ()| {
            Ok(world(lua).is_ok_and(|w| w.side == Side::Client && w.mode == RunMode::Play && w.has_peer))
        })?,
    )?;
    g.set(
        "time",
        lua.create_function(|lua, ()| Ok(world(lua).map(|w| w.time).unwrap_or(0.0)))?,
    )?;
    g.set(
        "view",
        lua.create_function(|lua, ()| {
            let w = world(lua)?;
            let v = w.input.view_size;
            Ok((v[0], v[1], w.input.mouse_xy[0], w.input.mouse_xy[1]))
        })?,
    )?;
    g.set(
        "gamepads",
        lua.create_function(|lua, ()| Ok(world(lua).map(|w| w.input.gamepads).unwrap_or(0)))?,
    )?;
    g.set(
        "mouse",
        lua.create_function(|lua, ()| {
            // (The World borrow ends before inst_value borrows it again.)
            let m = world(lua)?.input.mouse;
            match m {
                Some(m) => inst_value(lua, m),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    g.set(
        "menu_open",
        lua.create_function(|lua, ()| Ok(world(lua).is_ok_and(|w| w.input.menu_open)))?,
    )?;
    // Drawn box of a GuiObject last frame: x, y, w, h, canvas w, canvas h (or nil).
    g.set(
        "layout",
        lua.create_function(|lua, inst: Value| {
            let r = opt_inst(&inst).ok_or_else(|| rt_err("Instance expected"))?;
            let w = world(lua)?;
            Ok(match w.input.gui_layout.get(&r) {
                Some(b) => {
                    let c = if w.d().class_of(r).as_deref() == Some("ScrollingFrame") {
                        let cs = match w.d().prop(r, "CanvasSize") {
                            Some(Variant::UDim2(u)) => [u.x.scale, u.x.offset as f32, u.y.scale, u.y.offset as f32],
                            _ => [0.0, 0.0, 2.0, 0.0],
                        };
                        b.canvas_for(cs).or(b.canvas).unwrap_or([-1.0, -1.0])
                    } else {
                        b.canvas.unwrap_or([-1.0, -1.0])
                    };
                    let t = b.text.unwrap_or([-1.0, -1.0]);
                    let win = b.window.unwrap_or([-1.0, -1.0]);
                    MultiValue::from_iter([
                        Value::Number(b.pos[0] as f64),
                        Value::Number(b.pos[1] as f64),
                        Value::Number(b.size[0] as f64),
                        Value::Number(b.size[1] as f64),
                        Value::Number(c[0] as f64),
                        Value::Number(c[1] as f64),
                        Value::Number(t[0] as f64),
                        Value::Number(t[1] as f64),
                        Value::Number(win[0] as f64),
                        Value::Number(win[1] as f64),
                        Value::Boolean(b.text_fits),
                    ])
                }
                None => MultiValue::new(),
            })
        })?,
    )?;
    // objects_at({LayerCollector…}, x, y): GetGuiObjectsAtPosition's walk
    // (gui_input.luau), native: a test place's PlayerGui has ~4,600 GuiObjects and
    // Kohl's Admin asks on every mouse move over its buttons; walked in Luau
    // through the engine that was 80+ ms a call.
    g.set(
        "objects_at",
        lua.create_function(|lua, (guis, x, y): (Vec<Value>, f64, f64)| {
            let guis: Vec<Ref> = guis.iter().filter_map(opt_inst).collect();
            let hits = {
                let mut w = world(lua)?;
                objects_at(&mut w, &guis, x as f32, y as f32)
            };
            let out = lua.create_table_with_capacity(hits.len(), 0)?;
            for (i, r) in hits.into_iter().enumerate() {
                out.raw_set(i + 1, inst_value(lua, r)?)?;
            }
            Ok(out)
        })?,
    )?;
    // The viewport GUI's shared state (crates/rustudio-engine/src/gui.rs GuiShare).
    g.set(
        "focus",
        lua.create_function(|lua, ()| match crate::gui::share().focus {
            Some(r) => inst_value(lua, r),
            None => Ok(Value::Nil),
        })?,
    )?;
    g.set(
        "set_focus",
        lua.create_function(|_, inst: Value| {
            let r = opt_inst(&inst);
            let mut sh = crate::gui::share();
            sh.focus = r;
            sh.focus_req.push(r);
            Ok(())
        })?,
    )?;
    g.set(
        "sync_tb_sel",
        lua.create_function(|_, (inst, cur, sel): (Value, Option<i32>, Option<i32>)| {
            if let Some(r) = opt_inst(&inst) {
                let mut sh = crate::gui::share();
                if let Some(c) = cur {
                    sh.tb_cursor.insert(r, c);
                }
                if let Some(s) = sel {
                    sh.tb_sel.insert(r, s);
                }
                sh.tb_script_sel.push((r, cur, sel));
            }
            Ok(())
        })?,
    )?;
    g.set(
        "take_focus_click",
        lua.create_function(|_, inst: Value| {
            let Some(r) = opt_inst(&inst) else { return Ok(None) };
            let mut sh = crate::gui::share();
            if sh.tb_focus_click.is_some_and(|(fr, _)| fr == r) {
                Ok(sh.tb_focus_click.take().map(|(_, pos)| pos as i32))
            } else {
                Ok(None)
            }
        })?,
    )?;
    g.set(
        "set_text_silent",
        lua.create_function(|lua, (inst, text): (Value, String)| {
            if let Some(r) = opt_inst(&inst) {
                let mut w = world(lua)?;
                let d = w.dm();
                if d.exists(r) {
                    d.set_prop_live(r, rbx_dom_weak::ustr("Text"), Variant::String(text));
                }
            }
            Ok(())
        })?,
    )?;
    // Sync GuiService.SelectedCoreObject into the Document so gui_walk can draw
    // the white keyboard/gamepad focus ring around the selected CoreGui object.
    g.set(
        "set_selected_core",
        lua.create_function(|lua, (gs, inst): (Value, Value)| {
            if let Some(gs_r) = opt_inst(&gs) {
                let target = opt_inst(&inst).unwrap_or_else(Ref::none);
                let mut w = world(lua)?;
                let d = w.dm();
                if d.exists(gs_r) {
                    d.set_prop_live(gs_r, rbx_dom_weak::ustr("SelectedCoreObject"), Variant::Ref(target));
                }
            }
            Ok(())
        })?,
    )?;
    g.set(
        "set_core_menu_open",
        lua.create_function(|_, open: bool| {
            crate::gui::share().core_menu_open = open;
            Ok(())
        })?,
    )?;
    // Fast native class scan over DataModel skipping CorePackages (49k+ ModuleScripts),
    // replacing full-tree Lua game:GetDescendants() scans at Play startup.
    g.set(
        "find_classes",
        lua.create_function(|lua, classes: Vec<String>| {
            let found = {
                let w = world(lua)?;
                let d = w.d();
                let mut out = Vec::new();
                let mut stack = vec![d.dom.root_ref()];
                while let Some(r) = stack.pop() {
                    let Some(inst) = d.dom.get_by_ref(r) else { continue };
                    if inst.class == "CorePackages" {
                        continue;
                    }
                    if classes.iter().any(|c| rustudio_core::doc::is_a(&inst.class, c)) {
                        out.push(r);
                    }
                    for &child in inst.children().iter().rev() {
                        stack.push(child);
                    }
                }
                out
            };
            let t = lua.create_table_with_capacity(found.len(), 0)?;
            for (i, r) in found.into_iter().enumerate() {
                t.raw_set(i + 1, inst_value(lua, r)?)?;
            }
            Ok(t)
        })?,
    )?;
    let prompt_grid = std::cell::RefCell::new(PromptGrid::default());
    g.set(
        "prompt_origin_and_view",
        lua.create_function(|lua, (root, camera): (Value, Value)| -> mlua::Result<(LVector3, LCFrame)> {
            // Read root.Position and camera.CFrame straight from the Document
            // without going through Luau `__index` so `input_prompt_select` does
            // not prematurely trigger `signal_timing::flush_immediate` (which
            // misattributed 20 ms of unrelated guest signal flushes into prompt
            // selection).
            let r = opt_inst(&root).ok_or_else(|| rt_err("prompt_origin_and_view: root Instance expected"))?;
            let c = opt_inst(&camera).ok_or_else(|| rt_err("prompt_origin_and_view: camera Instance expected"))?;
            let w = world(lua)?;
            let d = w.d();
            let origin = rustudio_core::attachment::local(d, r, false).pos;
            let view = rustudio_core::attachment::local(d, c, false);
            Ok((LVector3(origin), LCFrame(view)))
        })?,
    )?;
    g.set(
        "prompt_candidates",
        lua.create_function(move |lua, (workspace, origin): (Value, LVector3)| -> mlua::Result<(Value, bool)> {
            // Return `nil` whenever zero enabled prompts are within either
            // `MaxActivationDistance` or `MaxIndicatorDistance` of `origin`
            // (skipping Luau table creation and per-prompt `__index` /
            // `WorldToViewportPoint` loops completely). When `last_cell == cell`
            // and no prompt mark fired, reuse `grid.last_candidates` and only
            // run the O(candidates) Rust range checks. The category lists are
            // compared too: activation -> indicator-only is a visible change
            // even when the union of candidates stays identical.
            let finite = origin.0.is_finite();
            let cell = finite.then(|| PromptGrid::cell(origin.0));
            let (found, changed) = {
                let mut w = world(lua)?;
                let mut grid = prompt_grid.borrow_mut();
                let sync_changed = grid.sync(w.dm(), opt_inst(&workspace));
                if !sync_changed && cell.is_some() && grid.last_cell == cell {
                    rustudio_core::bench::add("prompt_grid_skips", 1.0, 1);
                    if grid.last_candidates.is_empty() {
                        let changed = !grid.last_in_range.is_empty()
                            || !grid.last_activation.is_empty()
                            || !grid.last_indicators.is_empty();
                        grid.last_in_range.clear();
                        grid.last_activation.clear();
                        grid.last_indicators.clear();
                        return Ok((Value::Nil, changed));
                    }
                    let ranges = grid.filter_ranges(&grid.last_candidates, origin.0);
                    let set_changed = ranges.all != grid.last_in_range
                        || ranges.activation != grid.last_activation
                        || ranges.indicators != grid.last_indicators;
                    if ranges.all.is_empty() {
                        grid.last_in_range.clear();
                        grid.last_activation.clear();
                        grid.last_indicators.clear();
                        return Ok((Value::Nil, set_changed));
                    }
                    if set_changed {
                        grid.last_in_range = ranges.all.clone();
                        grid.last_activation = ranges.activation.clone();
                        grid.last_indicators = ranges.indicators.clone();
                    }
                    (ranges.all, set_changed)
                } else {
                    grid.last_cell = cell;
                    let near = grid.nearby(origin.0);
                    grid.last_candidates = near;
                    let ranges = grid.filter_ranges(&grid.last_candidates, origin.0);
                    grid.last_in_range = ranges.all.clone();
                    grid.last_activation = ranges.activation.clone();
                    grid.last_indicators = ranges.indicators.clone();
                    if ranges.all.is_empty() {
                        return Ok((Value::Nil, true));
                    }
                    (ranges.all, true)
                }
            };
            let out = lua.create_table_with_capacity(found.len(), 0)?;
            for (i, r) in found.into_iter().enumerate() {
                out.raw_set(i + 1, inst_value(lua, r)?)?;
            }
            Ok((Value::Table(out), changed))
        })?,
    )?;
    // In the idle path, preserve GetService("Players")'s lazy creation if
    // the service has gone away since other input stages last checked it.
    g.set(
        "prompt_idle_needs_context",
        lua.create_function(|lua, ()| {
            // Called only when both tracked and shown prompt sets are empty.
            rustudio_core::bench::add("input_prompt_idle_steps", 0.0, 1);
            let w = world(lua)?;
            let d = w.d();
            Ok(d.find_child(d.dom.root_ref(), "Players").is_none())
        })?,
    )?;
    // An idle publication only needs GetService's creation side effect. When
    // a service already exists under this DataModel, avoid entering Luau's
    // protected service/Parent lookup on every frame. A missing or replaced
    // root takes the original path, preserving lazy creation and errors.
    g.set(
        "prompt_idle_service_exists",
        lua.create_function(|lua, game: Value| {
            let Some(root) = opt_inst(&game) else { return Ok(false) };
            let w = world(lua)?;
            let d = w.d();
            Ok(root == d.dom.root_ref() && d.find_child(root, "ProximityPromptService").is_some())
        })?,
    )?;
    g.set(
        "prompt_diagnostics",
        lua.create_function(|_, (character, root, camera, enabled, world, positioned, close, screen, visible, zero_range, max_act, min_dist, root_mag): (bool, bool, bool, u32, u32, u32, u32, u32, u32, u32, f64, f64, f64)| {
            log::info!("Live prompt selection sample: character={character} root={root} camera={camera} enabled={enabled} in_workspace={world} positioned={positioned} in_range={close} on_screen={screen} shown={visible} zero_range={zero_range} max_act={max_act:.1} min_dist={min_dist:.1} root_mag={root_mag:.1}");
            Ok(())
        })?,
    )?;
    // Counter, not wall time: the live frame report divides this sum by
    // sample count. Never walk the tracked table to produce diagnostics.
    g.set(
        "prompt_count",
        lua.create_function(|_, count: u32| {
            rustudio_core::bench::add("input_prompt_tracked_count", f64::from(count), 1);
            Ok(())
        })?,
    )?;
    g.set(
        "profile_step",
        lua.create_function(|_, (phase, step, args): (u8, Function, MultiValue)| {
            let name = match phase {
                1 => "input_prune",
                2 => "input_styles",
                3 => "input_styles_rules",
                4 => "input_styles_index",
                5 => "input_styles_match",
                6 => "input_styles_apply",
                7 => "input_prompts",
                8 => "input_mouse",
                9 => "input_focus",
                10 => "input_topbar",
                11 => "input_roots",
                13 => "input_fx",
                14 => "input_inspect",
                15 => "input_tracking",
                16 => "input_tools",
                17 => "input_pages",
                18 => "input_drags",
                19 => "input_adorns",
                20 => "input_touch_buttons",
                21 => "input_tools_player",
                22 => "input_tools_character",
                23 => "input_tools_find",
                24 => "input_tools_events",
                25 => "input_prompt_start",
                26 => "input_prompt_holds",
                27 => "input_prompt_context",
                28 => "input_prompt_select",
                29 => "input_prompt_publish",
                30 => "input_prompt_service",
                31 => "input_prompt_enabled",
                // The three lookups inside `prompt_context`, so a costly
                // phase 27 splits into its player/character/camera pieces.
                32 => "input_prompt_player",
                33 => "input_prompt_char",
                34 => "input_prompt_camera",
                // The one query in `select_prompts` that walks the document
                // (the cell grid), apart from the per-prompt loop after it: a
                // frame whose `input_prompt_select` is 19 ms over forty
                // tracked prompts is this call, not the loop.
                35 => "input_prompt_candidates",
                _ => return Err(rt_err("unknown GUI step phase")),
            };
            let _scope = rustudio_core::bench::scope(name);
            step.call::<MultiValue>(args)
        })?,
    )?;
    g.set(
        "take_destroyed",
        lua.create_function(|lua, ()| {
            let refs = lua.app_data_mut::<GuiDestroyed>()
                .map(|mut pending| std::mem::take(&mut pending.0)).unwrap_or_default();
            if refs.is_empty() {
                return Ok(None);
            }
            let mut t: Option<Table> = None;
            for r in refs {
                if let Some(v) = cached_instance(lua, r) {
                    if t.is_none() { t = Some(lua.create_table()?); }
                    t.as_ref().unwrap().push(v)?;
                }
            }
            Ok(t)
        })?,
    )?;
    g.set(
        "style_moved_targets",
        lua.create_function(|lua, seeds: Vec<Value>| {
            let seeds = seeds.iter().filter_map(opt_inst).collect();
            let found = style_walk(world(lua)?.d(), Ref::none(), Some(seeds));
            let t = lua.create_table_with_capacity(found.len(), 0)?;
            for r in found {
                t.push(inst_value(lua, r)?)?;
            }
            Ok(t)
        })?,
    )?;
    // style_targets plus each node's ClassName, Name and tag set, read in one
    // native pass (the restyle index otherwise makes three Lua→Rust calls a
    // node, which dominates restyling CoreGui).
    let known_style_refs = std::rc::Rc::new(std::cell::RefCell::new(FxHashSet::<Ref>::default()));
    let known_for_index = std::rc::Rc::clone(&known_style_refs);
    g.set(
        "style_index",
        lua.create_function(move |lua, (root, seeds): (Value, Option<Vec<Value>>)| {
            let Some(root_r) = opt_inst(&root) else {
                return Ok((lua.create_table()?, lua.create_table()?, lua.create_table()?, lua.create_table()?));
            };
            let seeds = seeds.map(|values| values.iter().filter_map(opt_inst).collect());
            let _scope = rustudio_core::bench::scope("input_style_index");
            let found: Vec<(Ref, String, String, Vec<String>)> = {
                let w = world(lua)?;
                let d = w.d();
                style_walk(d, root_r, seeds).into_iter().filter_map(|r| {
                    let inst = d.dom.get_by_ref(r)?;
                    let tags = match inst.properties.get(&rbx_dom_weak::ustr("Tags")) {
                        Some(Variant::Tags(t)) => t.iter().map(|s| s.to_string()).collect(),
                        Some(Variant::BinaryString(b)) => rbx_dom_weak::types::Tags::decode(b.as_ref())
                            .map(|t| t.iter().map(|s| s.to_string()).collect())
                            .unwrap_or_default(),
                        _ => Vec::new(),
                    };
                    Some((r, inst.class.to_string(), inst.name.to_string(), tags))
                }).collect()
            };
            known_for_index.borrow_mut().extend(found.iter().map(|(r, ..)| *r));
            let nodes = lua.create_table_with_capacity(found.len(), 0)?;
            let classes = lua.create_table_with_capacity(found.len(), 0)?;
            let names = lua.create_table_with_capacity(found.len(), 0)?;
            let tag_sets = lua.create_table_with_capacity(found.len(), 0)?;
            for (i, (r, cls, name, tags)) in found.into_iter().enumerate() {
                nodes.raw_set(i + 1, inst_value(lua, r)?)?;
                classes.raw_set(i + 1, cls)?;
                names.raw_set(i + 1, name)?;
                let set = lua.create_table_with_capacity(0, tags.len())?;
                for t in tags {
                    set.raw_set(t, true)?;
                }
                tag_sets.raw_set(i + 1, set)?;
            }
            Ok((nodes, classes, names, tag_sets))
        })?,
    )?;
    g.set(
        "style_live",
        lua.create_function(|lua, inst: Value| {
            let Some(r) = opt_inst(&inst) else { return Ok(false) };
            let w = world(lua)?;
            Ok(!w.destroyed.contains(&r) && w.d().exists(r))
        })?,
    )?;
    let style_position = std::rc::Rc::new(std::cell::Cell::new(None));
    let style_position_for_check = std::rc::Rc::clone(&style_position);
    g.set(
        "style_rev_dirty",
        lua.create_function(move |lua, ()| {
            let w = world(lua)?;
            let d = w.d();
            Ok(style_position_for_check.get() != Some((d.id, d.style_revision)))
        })?,
    )?;
    g.set(
        "style_marks",
        lua.create_function(move |lua, roots: Option<Vec<Value>>| {
            let root_list: Option<Vec<Ref>> = roots.map(|values| {
                values.iter().filter_map(opt_inst).collect()
            });
            let (full, changes) = {
                let mut w = world(lua)?;
                let d = w.dm();
                let pos = Some((d.id, d.style_revision));
                let old = style_position.replace(pos);
                if old == pos {
                    return Ok((false, None));
                }
                let marks = d.take_style_marks();
                let same_doc = old.is_some_and(|(id, _)| id == d.id);
                let (full, marks) = match marks {
                    Marks::Some(marks) if same_doc => (false, marks),
                    _ => (true, Vec::new()),
                };
                let mut known = known_style_refs.borrow_mut();
                if full || !same_doc {
                    known.clear();
                }
                let is_style_config = |cls: &str| {
                    rustudio_core::doc::is_a(cls, "StyleBase")
                        || rustudio_core::doc::is_a(cls, "StyleDerive")
                        || rustudio_core::doc::is_a(cls, "StyleQuery")
                        || cls == "StyleLink"
                };
                let style_relevant_leaf = |cls: &str| {
                    rustudio_core::doc::is_a(cls, "GuiBase2d")
                        || rustudio_core::doc::is_a(cls, "UIBase")
                        || is_style_config(cls)
                };
                let mut changes = rustc_hash::FxHashMap::<Ref, bool>::default();
                // Mirror Roblox's `StyleEngine::ensureUnderRoot`: when active
                // `StyleLink` roots are supplied, ignore instances outside any
                // root (and not styling config nodes or root ancestors), so 3D
                // Workspace models/parts/folders never trigger Lua subtree walks.
                let mut root_set: Option<FxHashSet<Ref>> = root_list.map(|list| {
                    let mut set = FxHashSet::default();
                    for r in list {
                        set.insert(r);
                        known.insert(r);
                        if d.dom.get_by_ref(r).is_none() {
                            changes.insert(r, true);
                        }
                    }
                    set
                });
                if let Some(set) = root_set.as_mut() {
                    for mark in &marks {
                        let r = match *mark {
                            Mark::Tree(r) | Mark::Prop(r, _) => r,
                        };
                        if let Some(inst) = d.dom.get_by_ref(r) {
                            if inst.class.as_str() == "StyleLink" && inst.parent().is_some() {
                                set.insert(inst.parent());
                            }
                        }
                    }
                }
                let root_ancestors: FxHashSet<Ref> = if let Some(set) = root_set.as_ref() {
                    let mut anc = FxHashSet::default();
                    for &root_r in set {
                        let mut cur = d.dom.get_by_ref(root_r).map(|i| i.parent());
                        let mut hops = 0u32;
                        while let Some(p) = cur.filter(|p| p.is_some()) {
                            if !anc.insert(p) || hops >= 256 {
                                break;
                            }
                            cur = d.dom.get_by_ref(p).map(|i| i.parent());
                            hops += 1;
                        }
                    }
                    anc
                } else {
                    FxHashSet::default()
                };
                let under_any_root = |r: Ref, set: &FxHashSet<Ref>| -> bool {
                    let mut cur = r;
                    let mut hops = 0u32;
                    while cur.is_some() && hops < 256 {
                        if set.contains(&cur) {
                            return true;
                        }
                        cur = match d.dom.get_by_ref(cur) {
                            Some(inst) => inst.parent(),
                            None => break,
                        };
                        hops += 1;
                    }
                    false
                };
                for mark in marks {
                    let (r, is_tree) = match mark {
                        Mark::Tree(r) => (r, true),
                        Mark::Prop(r, _) => (r, false),
                    };
                    if let Some(inst) = d.dom.get_by_ref(r) {
                        if inst.children().is_empty() && !style_relevant_leaf(&inst.class) {
                            continue;
                        }
                        if let Some(set) = root_set.as_ref() {
                            if is_style_config(&inst.class)
                                || root_ancestors.contains(&r)
                                || under_any_root(r, set)
                            {
                                known.insert(r);
                            } else if !changes.contains_key(&r) && !known.remove(&r) {
                                continue;
                            }
                        } else {
                            known.insert(r);
                        }
                    } else if root_set.is_some() && !changes.contains_key(&r) && !known.remove(&r) {
                        continue;
                    }
                    if is_tree {
                        changes.insert(r, true);
                    } else {
                        changes.entry(r).or_insert(false);
                    }
                }
                (full, changes)
            };
            if changes.is_empty() {
                return Ok((full, None));
            }
            let out = lua.create_table_with_capacity(0, changes.len())?;
            for (r, tree) in changes {
                if let Ok(v) = inst_value(lua, r) {
                    out.raw_set(v, tree)?;
                }
            }
            Ok((full, Some(out)))
        })?,
    )?;
    let last_hover = std::cell::RefCell::new(rustc_hash::FxHashMap::<Ref, u8>::default());
    g.set(
        "style_hover_changes",
        lua.create_function(move |lua, ()| {
            let mut last = last_hover.borrow_mut();
            let mut now = {
                let sh = crate::gui::share();
                let mut now: rustc_hash::FxHashMap<_, _> = sh.hovered.iter().map(|&r| (r, 1u8)).collect();
                if let Some(r) = sh.pressed { *now.entry(r).or_default() |= 2; }
                now
            };
            let mut changed: Vec<_> = now.iter().filter_map(|(&r, &state)| (last.remove(&r) != Some(state)).then_some(r)).collect();
            changed.extend(last.keys().copied());
            std::mem::swap(&mut *last, &mut now);
            let out = lua.create_table_with_capacity(changed.len(), 0)?;
            for r in changed {
                if world(lua)?.d().exists(r) {
                    out.push(inst_value(lua, r)?)?;
                }
            }
            Ok(out)
        })?,
    )?;
    g.set(
        "style_state",
        lua.create_function(|lua, states: bool| {
            let (w, h) = {
                let world = world(lua)?;
                (world.input.view_size[0], world.input.view_size[1])
            };
            let hover = if states { compute_hover_sig().0 } else { 0 };
            Ok((w as f64, h as f64, hover))
        })?,
    )?;
    g.set(
        "focus_events",
        lua.create_function(|lua, ()| {
            let evs = std::mem::take(&mut crate::gui::share().focus_events);
            let out = lua.create_table()?;
            for (r, gained, enter, by) in evs {
                let t = lua.create_table()?;
                t.set("box", inst_value(lua, r)?)?;
                t.set("gained", gained)?;
                t.set("enter", enter)?;
                if let Some((b, x, y)) = by {
                    t.set("button", b)?;
                    t.set("x", x)?;
                    t.set("y", y)?;
                }
                out.push(t)?;
            }
            Ok(out)
        })?,
    )?;
    // Mouse presses / releases since the last call: {button, down, gui}.
    g.set(
        "mouse_edges",
        lua.create_function(|lua, ()| {
            let evs = std::mem::take(&mut crate::gui::share().mouse_edges);
            let out = lua.create_table()?;
            for (b, down, gui) in evs {
                let t = lua.create_table()?;
                t.set("button", b)?;
                t.set("down", down)?;
                t.set("gui", gui)?;
                out.push(t)?;
            }
            Ok(out)
        })?,
    )?;
    // The mouse's ray into the world this frame (origin, unit direction).
    g.set(
        "mouse_ray",
        lua.create_function(|lua, ()| {
            let (o, d) = world(lua)?.input.mouse_ray;
            Ok((
                LVector3(o).into_value(),
                LVector3(d.normalize_or_zero()).into_value(),
            ))
        })?,
    )?;
    // ParticleEmitter2D:Emit(n) / Clear() (n = 0) for the GUI walk.
    g.set(
        "p2d",
        lua.create_function(|_, (inst, n): (Value, u32)| {
            if let Some(r) = opt_inst(&inst) {
                crate::gui::share().p2d.push((r, n));
            }
            Ok(())
        })?,
    )?;
    g.set(
        "drags",
        lua.create_function(|lua, ()| {
            let evs = std::mem::take(&mut crate::gui::share().drags);
            let out = lua.create_table()?;
            for (r, kind, x, y, finger) in evs {
                let t = lua.create_table()?;
                t.set("obj", inst_value(lua, r)?)?;
                t.set("kind", kind)?;
                t.set("x", x)?;
                t.set("y", y)?;
                t.set("finger", finger)?;
                out.push(t)?;
            }
            Ok(out)
        })?,
    )?;
    g.set(
        "hover_state",
        lua.create_function(|_, inst: Value| {
            let Some(r) = opt_inst(&inst) else { return Ok((false, false)) };
            let sh = crate::gui::share();
            Ok((sh.hovered.contains(&r), sh.pressed == Some(r)))
        })?,
    )?;
    g.set(
        "image_loaded",
        lua.create_function(|_, id: String| Ok(!id.is_empty() && crate::gui::share().loaded.contains(&id)))?,
    )?;
    g.set(
        "buttons",
        lua.create_function(|_, ()| {
            let b = crate::gui::share().buttons;
            Ok((b[0], b[1], b[2]))
        })?,
    )?;
    g.set(
        "content_text",
        lua.create_function(|_, s: String| Ok(crate::gui::content_text(&s)))?,
    )?;
    g.set(
        "set_page",
        lua.create_function(|_, (lay, from, to, alpha, dir): (Value, Value, Value, f32, Option<i8>)| {
            let Some(l) = opt_inst(&lay) else { return Ok(()) };
            let mut sh = crate::gui::share();
            match opt_inst(&to) {
                Some(t) => {
                    sh.pages.insert(l, (opt_inst(&from).unwrap_or(t), t, alpha, dir.unwrap_or(0)));
                }
                None => {
                    sh.pages.remove(&l);
                }
            }
            sh.pages_rev = sh.pages_rev.wrapping_add(1);
            Ok(())
        })?,
    )?;
    g.set(
        "page_scrolls",
        lua.create_function(|lua, ()| {
            let evs = std::mem::take(&mut crate::gui::share().page_scrolls);
            let out = lua.create_table()?;
            for (lay, dir) in evs {
                let t = lua.create_table()?;
                t.set("layout", inst_value(lua, lay)?)?;
                t.set("dir", dir)?;
                out.push(t)?;
            }
            Ok(out)
        })?,
    )?;
    g.set(
        "camera",
        lua.create_function(|lua, ()| {
            // The client camera's position (BillboardGui.CurrentDistance).
            let w = world(lua)?;
            let d = w.d();
            let cam = d
                .workspace()
                .and_then(|ws| match d.prop(ws, "CurrentCamera") {
                    Some(Variant::Ref(c)) if d.exists(c) => Some(c),
                    _ => None,
                });
            Ok(match cam.and_then(|c| d.prop(c, "CFrame")) {
                Some(Variant::CFrame(cf)) => (cf.position.x as f64, cf.position.y as f64, cf.position.z as f64, true),
                _ => (0.0, 0.0, 0.0, false),
            })
        })?,
    )?;
    g.set(
        "make_object",
        lua.create_function(|_, (class, methods): (String, Table)| {
            methods.raw_set("__class", class.as_str())?;
            Ok(LObject { class, methods })
        })?,
    )?;
    // Match the device input reported by UserInputService. The CoreScripts
    // and custom prompt UIs use PromptShown's input type to choose controls.
    g.set(
        "prompt_uses_touch",
        lua.create_function(|_, ()| Ok(crate::touch_input::game_touch()))?,
    )?;
    // Default proximity prompt UI:
    // 1. If CoreScripts already installed `CoreScripts/ProximityPrompt`, run
    //    our built-in UI in guard mode (`guard_mode = true`) so it avoids
    //    duplicating CoreScripts' BillboardGui while still guaranteeing a
    //    visible, tappable prompt if CoreScripts' script failed on mobile.
    // 2. Otherwise try Studio's `CoreScripts/ProximityPrompt.lua` with its
    //    CoreGui shims, falling back directly to our built-in Luau prompt UI
    //    (`guard_mode = false`) whenever Studio's source is absent or fails
    //    shim matching.
    g.set(
        "prompt_ui",
        lua.create_function(|lua, ()| -> mlua::Result<(Value, bool)> {
            let core_has_prompt = world(lua).is_ok_and(|w| {
                w.core_scripts.scripts.contains_key("CoreScripts/ProximityPrompt")
            });
            if core_has_prompt {
                log::info!("Live prompt UI: CoreScripts/ProximityPrompt installed; loading built-in guard fallback");
                let f = lua
                    .load(LUAU_PROMPT_UI)
                    .set_name("=rustudio.proximity_prompt_ui")
                    .into_function()?;
                return Ok((Value::Function(f), true));
            }
            if let Some(dir) = rustudio_core::default_scripts::studio_dir() {
                let path = dir.join("ExtraContent/scripts/CoreScripts/CoreScripts/ProximityPrompt.lua");
                if let Ok(mut src) = std::fs::read_to_string(&path) {
                    let shims: [(&str, &str); 6] = [
                        ("local CoreGui = game:GetService(\"CoreGui\")\n", ""),
                        ("local CorePackages = game:GetService(\"CorePackages\")\n", ""),
                        ("local RobloxGui = CoreGui.RobloxGui\n", ""),
                        (
                            "local CoreUtility = require(RobloxGui.Modules.CoreUtility)",
                            "local CoreUtility = { waitForChildOfClass = function(p, c) local x = p:FindFirstChildOfClass(c) while not x do p.ChildAdded:Wait() x = p:FindFirstChildOfClass(c) end return x end }",
                        ),
                        (
                            "local AppFonts = require(CorePackages.Workspace.Packages.Style).AppFonts",
                            "local AppFonts = { default = { getMedium = function() return Enum.Font.BuilderSansMedium end } }",
                        ),
                        ("UserInputService:GetPlatform() == Enum.Platform.OSX", "false"),
                    ];
                    let mut matched = true;
                    for (from, to) in shims {
                        if !src.contains(from) {
                            matched = false;
                            break;
                        }
                        src = src.replacen(from, to, 1);
                    }
                    if matched {
                        log::info!("Live prompt UI: Studio fallback source loaded");
                        let f = lua
                            .load(src)
                            .set_name("=CoreGui.RobloxGui.CoreScripts/ProximityPrompt")
                            .set_environment(crate::globals_parity::new_privileged_env(lua, None)?)
                            .into_function()?;
                        return Ok((Value::Function(f), false));
                    }
                    log::info!("Live prompt UI: Studio source shims did not match; using built-in fallback UI");
                }
            }
            log::info!("Live prompt UI: built-in fallback UI loaded");
            let f = lua
                .load(LUAU_PROMPT_UI)
                .set_name("=rustudio.proximity_prompt_ui")
                .into_function()?;
            Ok((Value::Function(f), false))
        })?,
    )?;
    // ContextActionService's touch buttons without Roblox's CoreScripts
    // (context_action_touch.luau, what their ContextActionTouch draws):
    // the chunk, for gui_input.luau to run with the LocalPlayer's PlayerGui
    // once it is there (start_touch_buttons); nil when there is nothing to
    // draw — no touch screen (`touch_input::game_touch`; a phone, or a
    // test's TEST_GAME_TOUCH) — or the CoreScripts run and theirs does.
    g.set(
        "touch_buttons_ui",
        lua.create_function(|lua, ()| {
            if !crate::touch_input::game_touch() || world(lua).is_ok_and(|w| !w.core_scripts.scripts.is_empty()) {
                return Ok(Value::Nil);
            }
            let f = lua.load(LUAU_TOUCH_BUTTONS).set_name("=rustudio.context_action_touch").into_function()?;
            Ok(Value::Function(f))
        })?,
    )?;
    // Studio's legacy Dialog conversations (CoreScripts/MainBotChatScript2.lua
    // from the Studio install): its CoreGui-only pieces (RobloxGui, the
    // SetDialogInUse remote, three CoreGui modules, analytics, core actions,
    // SignalDialogChoiceSelected, the dialog collection) point at stand-ins
    // gui_input.luau passes in as `...`.
    g.set(
        "dialog_ui",
        lua.create_function(|lua, ()| {
            let Some(dir) = rustudio_core::default_scripts::studio_dir() else { return Ok(Value::Nil) };
            let path = dir.join("ExtraContent/scripts/CoreScripts/CoreScripts/MainBotChatScript2.lua");
            let Ok(mut src) = std::fs::read_to_string(&path) else { return Ok(Value::Nil) };
            let once: [(&str, &str); 14] = [
                ("local CoreGui = game:GetService(\"CoreGui\")", "local CoreGui = __D.coregui"),
                ("local CorePackages = game:GetService(\"CorePackages\")", ""),
                ("local RobloxGui = CoreGui.RobloxGui", "local RobloxGui = __D.robloxgui"),
                ("local RobloxReplicatedStorage = game:GetService('RobloxReplicatedStorage')", "local RobloxReplicatedStorage = __D.rrs"),
                ("local AnalyticsService = game:GetService(\"RbxAnalyticsService\")", "local AnalyticsService = __D.analytics"),
                ("require(RobloxGui.Modules.TenFootInterface)", "__D.tenfoot"),
                ("require(RobloxGui.Modules.Settings.Utility)", "__D.utility"),
                ("require(RobloxGui.Modules.GameTranslator)", "__D.translator"),
                ("currentConversationDialog:SignalDialogChoiceSelected(localPlayer, dialogChoice)", "__D.signal(currentConversationDialog, localPlayer, dialogChoice)"),
                ("game:GetService(\"Chat\"):ChatLocal(...)", "__D.chat_local(...)"),
                ("game:GetService(\"CollectionService\").ItemAdded", "__D.item_added"),
                ("game:GetService(\"CollectionService\").ItemRemoved", "__D.item_removed"),
                ("game:GetService(\"CollectionService\"):GetCollection(\"Dialog\")", "__D.dialogs()"),
                ("local getClosestDialogToPosition = guiService.GetClosestDialogToPosition", "local getClosestDialogToPosition = __D.closest"),
            ];
            for (from, to) in once {
                if !src.contains(from) {
                    return Ok(Value::Nil);
                }
                src = src.replacen(from, to, 1);
            }
            src = src
                .replace("RobloxLocked = true", "Archivable = true")
                .replace("BindCoreAction", "BindAction")
                .replace("UnbindCoreAction", "UnbindAction")
                .replace("SelectedCoreObject", "SelectedObject")
                .replace("game:GetEngineFeature(\"ClosestVisibleDialogAPI\")", "false");
            let src = format!("local __D = ...\n{src}");
            let f = lua.load(src).set_name("=CoreGui.RobloxGui.CoreScripts/MainBotChatScript2").set_environment(crate::globals_parity::new_privileged_env(lua, None)?).into_function()?;
            Ok(Value::Function(f))
        })?,
    )?;
    // TextGenerator: Studio's user-auth generateText call on a worker
    // thread (the login session); the Luau polls it.
    g.set(
        "textgen_start",
        lua.create_function(|_, (universe, body): (i64, String)| {
            let url = format!("https://apis.roblox.com/user/cloud/v2/universes/{universe}:generateText");
            Ok(super::avatar::web::start("POST", url, Some(body)))
        })?,
    )?;
    // A read-only GET through the login session (poll with textgen_poll).
    g.set(
        "web_get",
        lua.create_function(|_, url: String| {
            if !url.starts_with("https://avatar.roblox.com/") {
                return Err(rt_err("web_get: only the avatar API"));
            }
            Ok(super::avatar::web::start("GET", url, None))
        })?,
    )?;
    g.set(
        "textgen_poll",
        lua.create_function(|lua, id: u64| {
            Ok(match super::avatar::web::poll(id) {
                None => MultiValue::new(),
                Some(Ok((status, text))) => MultiValue::from_vec(vec![
                    Value::Integer(status as i64),
                    Value::String(lua.create_string(text)?),
                ]),
                Some(Err(e)) => MultiValue::from_vec(vec![Value::Integer(0), Value::String(lua.create_string(e)?)]),
            })
        })?,
    )?;
    g.set(
        "http_error",
        lua.create_function(|_, status: u16| Ok(super::avatar::web::http_error(status)))?,
    )?;
    // ViewportFrame:CaptureSnapshotAsync: queue on the renderer, poll from Luau.
    g.set(
        "vf_snap_start",
        lua.create_function(|_, vf: LInst| Ok(crate::gui::vf_snap_request(vf.0)))?,
    )?;
    g.set(
        "vf_snap_poll",
        lua.create_function(|lua, id: u64| match crate::gui::vf_snap_poll(id) {
            None => Ok(Value::Nil),
            Some(uri) => Ok(Value::String(lua.create_string(uri)?)),
        })?,
    )?;
    // The inspect menu: set(view table or nil) / closed() (taken once).
    g.set(
        "inspect_set",
        lua.create_function(|_, v: Option<Table>| {
            let mut sh = crate::gui::share();
            sh.inspect = match v {
                None => None,
                Some(t) => {
                    let mut items = Vec::new();
                    if let Ok(list) = t.get::<Table>("items") {
                        for it in list.sequence_values::<Table>() {
                            let it = it?;
                            items.push((it.get::<String>("name").unwrap_or_default(), it.get::<Option<i64>>("price").unwrap_or(None)));
                        }
                    }
                    let scroll = sh.inspect.as_ref().map(|i| i.scroll).unwrap_or(0.0);
                    Some(crate::gui::InspectView {
                        title: t.get("title").unwrap_or_default(),
                        robux: t.get("robux").unwrap_or(0),
                        items,
                        loading: t.get("loading").unwrap_or(false),
                        scroll,
                    })
                }
            };
            Ok(())
        })?,
    )?;
    g.set(
        "inspect_closed",
        lua.create_function(|_, ()| Ok(std::mem::take(&mut crate::gui::share().inspect_closed)))?,
    )?;
    g.set("new_input_object", lua.create_function(|lua, t: Table| input_object(lua, t))?)?;
    // send(inst, kind, ...): an engine message to the server's copy of inst
    // (the client's prompt input; see `engine_message`).
    g.set(
        "send",
        lua.create_function(|lua, args: MultiValue| {
            let mut it = args.into_iter();
            let r = it.next().as_ref().and_then(opt_inst).ok_or_else(|| rt_err("send: Instance expected"))?;
            let mut xs = vec![Xfer::Str(ENGINE_MSG.to_vec())];
            xs.extend(it.map(|v| export(&v, 0)));
            let mut w = world(lua)?;
            if w.side == Side::Client {
                w.outbox.push(RemoteMsg { inst: r, kind: RemoteKind::Event, args: xs });
            }
            Ok(())
        })?,
    )?;
    #[cfg(test)]
    {
        g.set("test_mode", true)?;
        lua.globals().set("__test_gui_input_glue", g.clone())?;
    }
    let m: Table = lua
        .load(include_str!("gui_input.luau"))
        .set_name("=rustudio.gui_input")
        .call(g)?;
    m.set("defaults", lua.create_table()?)?;
    lua.set_named_registry_value("rs_gui_input", m)?;
    Ok(())
}

/// First argument marking a client → server message as the engine's own
/// (not a RemoteEvent's).
const ENGINE_MSG: &[u8] = b"\x01rustudio.gui_input";

/// Whether a client → server message is one of this domain's (play.rs
/// hands those to `engine_message` instead of OnServerEvent).
pub fn is_engine_msg(args: &[Xfer]) -> bool {
    matches!(args.first(), Some(Xfer::Str(s)) if s.as_slice() == ENGINE_MSG)
}

/// The server's side of an engine message: the prompt events the client's
/// input caused, fired on the server's prompt (gui_input.luau remote_in).
pub fn engine_message(rt: &Runtime, inst: Ref, player: Ref, args: &[Xfer], map: &dyn Fn(Ref) -> Option<Ref>) {
    let lua = &rt.lua;
    let run = || -> mlua::Result<()> {
        let f: Function = module(lua)?.get("remote_in")?;
        let mut vals = vec![inst_value(lua, inst)?, inst_value(lua, player)?];
        for a in args.iter().skip(1) {
            vals.push(import(lua, a, map)?);
        }
        f.call::<()>(MultiValue::from_vec(vals))
    };
    if let Err(e) = run() {
        if let Ok(mut w) = world(lua) {
            w.output.push((rustudio_core::log::Level::Error, format!("gui_input: {}", error_message(&e))));
        }
    }
    rt.dispatch();
}

/// Fires the focus changes queued so far (FocusLost of a box a press left)
/// before the GUI events of the same frame are fired.
pub fn focus_now(lua: &Lua) {
    if crate::gui::share().focus_events.is_empty() {
        return;
    }
    lua.remove_app_data::<EditStepCache>();
    if let Ok(f) = module(lua).and_then(|m| m.get::<Function>("focus_now")) {
        let _ = f.call::<()>(());
    }
}

/// Applies one TextBox edit/navigation commit from the UI thread in Roblox's exact
/// signal order: commit all new values first, then fire CursorPosition -> SelectionStart -> Text.
pub fn apply_textbox_edit(
    lua: &Lua,
    r: Ref,
    text: Option<String>,
    cursor: Option<i32>,
    selection: Option<i32>,
) {
    lua.remove_app_data::<EditStepCache>();
    let Ok(inst) = inst_value(lua, r) else { return };
    let Ok(f) = module(lua).and_then(|m| m.get::<Function>("apply_textbox_edit")) else { return };
    let _ = f.call::<()>((inst, text, cursor, selection));
}

/// Checks whether a GuiObject's `GuiState` transitioned (hover / press / focus)
/// and fires `Changed` / `GetPropertyChangedSignal("GuiState")` if so.
pub fn check_gui_state(lua: &Lua, r: Ref) {
    let Ok(inst) = inst_value(lua, r) else { return };
    let Ok(f) = module(lua).and_then(|m| m.get::<Function>("check_gui_state")) else { return };
    let _ = f.call::<()>(inst);
}

#[derive(Default)]
struct EditStepCache {
    primed: bool,
    busy: bool,
    doc_id: u64,
    tree_rev: u64,
    style_rev: u64,
    view_size: [u32; 2],
    mouse_xy: [u32; 2],
    hover_sig: i64,
}

fn compute_hover_sig() -> (i64, bool) {
    use std::hash::{Hash, Hasher};
    let sh = crate::gui::share();
    let has_events = !sh.focus_events.is_empty() || !sh.mouse_edges.is_empty();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    sh.pressed.hash(&mut h);
    sh.focus.hash(&mut h);
    sh.hovered.len().hash(&mut h);
    let mut x = 0u64;
    for r in &sh.hovered {
        let mut rh = std::collections::hash_map::DefaultHasher::new();
        r.hash(&mut rh);
        x ^= rh.finish();
    }
    x.hash(&mut h);
    ((h.finish() & 0x001f_ffff_ffff_ffff) as i64, has_events)
}

pub fn step(lua: &Lua, dt: f64) -> mlua::Result<()> {
    let (side, edit_key) = match world(lua) {
        Ok(w) => {
            let key = if w.mode == RunMode::Edit {
                let d = w.d();
                Some((
                    d.id,
                    d.tree_revision,
                    d.style_revision,
                    [w.input.view_size[0].to_bits(), w.input.view_size[1].to_bits()],
                    [w.input.mouse_xy[0].to_bits(), w.input.mouse_xy[1].to_bits()],
                ))
            } else {
                None
            };
            (Some(w.side), key)
        }
        Err(_) => (None, None),
    };
    if let Some((doc_id, tree_rev, style_rev, view_size, mouse_xy)) = edit_key {
        let (hover_sig, has_events) = compute_hover_sig();
        let skip = !has_events
            && lua.app_data_ref::<EditStepCache>().is_some_and(|c| {
                c.primed
                    && !c.busy
                    && c.doc_id == doc_id
                    && c.tree_rev == tree_rev
                    && c.style_rev == style_rev
                    && c.view_size == view_size
                    && c.mouse_xy == mouse_xy
                    && c.hover_sig == hover_sig
            });
        if skip {
            return Ok(());
        }
        let _scope = rustudio_core::bench::scope(if side == Some(Side::Server) {
            "input_step_server"
        } else {
            "input_step_client"
        });
        let Ok(m) = module(lua) else { return Ok(()) };
        let f: Function = m.get("step")?;
        let busy = match f.call::<bool>(dt) {
            Ok(b) => b,
            Err(e) => {
                if let Ok(mut w) = world(lua) {
                    w.output.push((rustudio_core::log::Level::Error, format!("gui_input step: {}", error_message(&e))));
                }
                true
            }
        };
        let (hover_after, _) = compute_hover_sig();
        let (tree_after, style_after) = world(lua)
            .map(|w| (w.d().tree_revision, w.d().style_revision))
            .unwrap_or((tree_rev, style_rev));
        lua.set_app_data(EditStepCache {
            primed: true,
            busy,
            doc_id,
            tree_rev: tree_after,
            style_rev: style_after,
            view_size,
            mouse_xy,
            hover_sig: hover_after,
        });
        return Ok(());
    }
    let _scope = rustudio_core::bench::scope(if side == Some(Side::Server) {
        "input_step_server"
    } else {
        "input_step_client"
    });
    let Ok(m) = module(lua) else { return Ok(()) };
    let f: Function = m.get("step")?;
    if let Err(e) = f.call::<Value>(dt) {
        if let Ok(mut w) = world(lua) {
            w.output.push((rustudio_core::log::Level::Error, format!("gui_input step: {}", error_message(&e))));
        }
    }
    Ok(())
}

#[cfg(test)]
mod prompt_grid_tests {
    use super::PromptGrid;
    use glam::Vec3;
    use rbx_dom_weak::{ustr, InstanceBuilder};
    use rbx_dom_weak::types::{CFrame, Matrix3, Ref, Variant, Vector3};
    use rustudio_core::doc::Document;

    fn at(x: f32, y: f32, z: f32) -> CFrame {
        CFrame::new(Vector3::new(x, y, z), Matrix3::identity())
    }

    /// The skip the live report measures (`prompt_grid_skips`): a frame that
    /// marked nothing prompt-relevant must say so, and every property the
    /// selection loop compares a candidate on must mark. `Enabled` is the one
    /// that is not a frame, and the one whose absence would freeze the prompt
    /// UI behind a skip.
    #[test]
    fn gui_prompt_grid_reports_whether_its_answer_could_have_changed() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let part = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", at(0.0, 0.0, 0.0)));
        let prompt = d.dom.insert(part, InstanceBuilder::new("ProximityPrompt").with_property("MaxActivationDistance", 10.0f32));
        d.mark_tree(prompt);
        let mut grid = PromptGrid::default();
        // The first call rebuilds: a reader's first `marks_for` is All.
        assert!(grid.sync(&mut d, Some(ws)));
        assert_eq!(grid.nearby(Vec3::ZERO), [prompt]);
        // Nothing marked since: the selection reading it again would get the
        // same candidates, so the Lua side may reuse the ones it holds.
        assert!(!grid.sync(&mut d, Some(ws)));
        d.set_prop_live(prompt, ustr("Enabled"), Variant::Bool(false));
        assert!(grid.sync(&mut d, Some(ws)));
        assert!(!grid.sync(&mut d, Some(ws)));
    }

    #[test]
    fn gui_prompt_grid_updates_only_relevant_cells_and_ancestry() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let folder = d.dom.insert(ws, InstanceBuilder::new("Folder"));
        let part = d.dom.insert(folder, InstanceBuilder::new("Part").with_property("CFrame", at(-33.0, 0.0, 0.0)));
        let attachment = d.dom.insert(part, InstanceBuilder::new("Attachment").with_property("CFrame", at(32.0, 0.0, 0.0)));
        let mut grid = PromptGrid::default();
        grid.sync(&mut d, Some(ws));
        let prompt = d.dom.insert(attachment, InstanceBuilder::new("ProximityPrompt").with_property("MaxActivationDistance", 10.0f32));
        d.mark_tree(prompt);
        grid.sync(&mut d, Some(ws));
        assert_eq!(grid.nearby(Vec3::ZERO), [prompt]);

        d.set_prop_live(part, ustr("CFrame"), Variant::CFrame(at(32.0, 0.0, 0.0)));
        grid.sync(&mut d, Some(ws));
        assert!(grid.nearby(Vec3::ZERO).is_empty());
        assert_eq!(grid.nearby(Vec3::splat(63.0)), [prompt]);

        d.dom.get_by_ref_mut(attachment).unwrap().properties.insert(ustr("CFrame"), Variant::CFrame(at(-33.0, 0.0, 0.0)));
        d.mark_prop(attachment, ustr("Position"));
        grid.sync(&mut d, Some(ws));
        assert_eq!(grid.nearby(Vec3::ZERO), [prompt]);

        d.dom.transfer_within(folder, Ref::none());
        d.mark_tree(folder);
        grid.sync(&mut d, Some(ws));
        assert!(grid.nearby(Vec3::ZERO).is_empty());
        d.dom.transfer_within(folder, ws);
        d.mark_tree(folder);
        grid.sync(&mut d, Some(ws));
        assert_eq!(grid.nearby(Vec3::ZERO), [prompt]);

        d.dom.destroy(folder);
        d.mark_tree(folder);
        grid.sync(&mut d, Some(ws));
        assert!(grid.entries.is_empty());
        assert!(grid.dependents.is_empty());
        assert!(grid.cells.is_empty());
    }

    #[test]
    fn gui_prompt_grid_preserves_long_ranges_and_tracks_model_pivots() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let part = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", at(96.0, 0.0, 0.0)));
        let long = d.dom.insert(part, InstanceBuilder::new("ProximityPrompt").with_property("MaxActivationDistance", 100.0f32));
        let model = d.dom.insert(ws, InstanceBuilder::new("Model"));
        let pivot = d.dom.insert(model, InstanceBuilder::new("ProximityPrompt"));
        let mut grid = PromptGrid::default();
        grid.sync(&mut d, Some(ws));
        let nearby = grid.nearby(Vec3::ZERO);
        assert_eq!(nearby.len(), 2);
        assert!(nearby.contains(&long));
        assert!(nearby.contains(&pivot));

        d.set_prop_live(long, ustr("MaxActivationDistance"), Variant::Float32(10.0));
        grid.sync(&mut d, Some(ws));
        assert_eq!(grid.nearby(Vec3::ZERO), [pivot]);

        let model_part = d.dom.insert(model, InstanceBuilder::new("Part").with_property("CFrame", at(96.0, 0.0, 0.0)));
        d.mark_tree(model_part);
        grid.sync(&mut d, Some(ws));
        assert!(grid.nearby(Vec3::ZERO).is_empty());
        d.set_prop_live(model_part, ustr("CFrame"), Variant::CFrame(at(0.0, 0.0, 0.0)));
        grid.sync(&mut d, Some(ws));
        assert_eq!(grid.nearby(Vec3::ZERO), [pivot]);
    }

    #[test]
    fn gui_prompt_grid_tracks_indicator_ranges_and_category_changes() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let part = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", at(5.0, 0.0, 0.0)));
        let prompt = d.dom.insert(part, InstanceBuilder::new("ProximityPrompt")
            .with_property("MaxActivationDistance", 5.0f32)
            .with_property("MaxIndicatorDistance", 10.0f32));
        let mut grid = PromptGrid::default();
        grid.sync(&mut d, Some(ws));

        // At the activation boundary the reference admits only the indicator:
        // activation is strict, while a positive indicator range is inclusive.
        let boundary = grid.filter_ranges(&[prompt], Vec3::ZERO);
        assert_eq!(boundary.all, [prompt]);
        assert!(boundary.activation.is_empty());
        assert_eq!(boundary.indicators, [prompt]);

        // The union stays unchanged when the same prompt becomes an activation
        // candidate. The category lists are what make that transition visible
        // to the Luau selection cache.
        let inside = grid.filter_ranges(&[prompt], Vec3::new(1.0, 0.0, 0.0));
        assert_eq!(inside.all, boundary.all);
        assert_eq!(inside.activation, [prompt]);
        assert_ne!(inside.activation, boundary.activation);
        assert_eq!(inside.indicators, boundary.indicators);

        // An indicator range larger than one grid cell must keep the prompt in
        // the fallback set until both ranges shrink back into that cell.
        let far_part = d.dom.insert(ws, InstanceBuilder::new("Part").with_property("CFrame", at(96.0, 0.0, 0.0)));
        let far = d.dom.insert(far_part, InstanceBuilder::new("ProximityPrompt")
            .with_property("MaxActivationDistance", 1.0f32)
            .with_property("MaxIndicatorDistance", 50.0f32));
        d.mark_tree(far);
        grid.sync(&mut d, Some(ws));
        assert!(grid.nearby(Vec3::ZERO).contains(&far));
        d.set_prop_live(far, ustr("MaxIndicatorDistance"), Variant::Float32(1.0));
        grid.sync(&mut d, Some(ws));
        assert!(!grid.nearby(Vec3::ZERO).contains(&far));
    }
}

#[cfg(test)]
mod startup_regression_tests {
    #[test]
    fn gui_input_module_compiles_and_initializes_runtime() {
        // Runtime::new installs the exact embedded Luau chunk used by plugins,
        // Solo and the live client. Compilation failures cannot be caught by
        // cargo check or by packaging an APK alone.
        let _runtime = crate::runtime::Runtime::new().expect("GUI input must compile and install in every runtime");
    }
}

#[cfg(test)]
mod tool_watch_tests {
    use super::ToolWatch;
    use rbx_dom_weak::{ustr, InstanceBuilder};
    use rbx_dom_weak::types::{Ref, Variant};
    use rustudio_core::doc::Document;

    #[test]
    fn tool_watch_invalidates_only_for_relevant_inputs() {
        let mut d = Document::new_place();
        let root = d.dom.root_ref();
        let players = d.find_child(root, "Players").unwrap();
        let ws = d.workspace().unwrap();
        let player = d.dom.insert(players, InstanceBuilder::new("Player"));
        let character = d.dom.insert(ws, InstanceBuilder::new("Model"));
        d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(player));
        d.set_prop_live(player, ustr("Character"), Variant::Ref(character));
        let mut watch = ToolWatch::capture(&d, Some(player), Some(character));
        assert!(!watch.changed(&d));
        d.set_prop_live(ws, ustr("Gravity"), Variant::Float32(100.0));
        assert!(!watch.changed(&d), "unrelated property changes do not rescan tools");
        let unrelated = d.dom.insert(ws, InstanceBuilder::new("Part"));
        d.mark_tree(unrelated);
        assert!(!watch.changed(&d), "unrelated tree changes do not rescan tools");
        let tool = d.dom.insert(character, InstanceBuilder::new("Tool"));
        d.mark_tree(tool);
        assert!(watch.changed(&d));
        watch = ToolWatch::capture(&d, Some(player), Some(character));
        d.dom.transfer_within(tool, Ref::none());
        d.mark_tree(tool);
        assert!(watch.changed(&d), "moving the selected tool away is observed");
        watch = ToolWatch::capture(&d, Some(player), Some(character));
        let replacement = d.dom.insert(ws, InstanceBuilder::new("Model"));
        d.mark_tree(replacement);
        d.set_prop_live(player, ustr("Character"), Variant::Ref(replacement));
        assert!(watch.changed(&d), "character replacement is observed");
        watch = ToolWatch::capture(&d, Some(player), Some(replacement));
        d.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(Ref::none()));
        assert!(watch.changed(&d), "LocalPlayer replacement is observed");
        assert!(watch.changed(&Document::new_place()), "a new document invalidates the watch");
    }
}
