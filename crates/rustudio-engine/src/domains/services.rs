//! Engine API domain: services (core engine services). See crates/rustudio-engine/src/domains/mod.rs
//! for the hook contract and checks/parity/services.md for what was measured.
//!
//! Every behaviour here was checked against Studio 0.744 in an offline Studio, in
//! a Run test from a server Script unless noted. Where Studio has no real
//! backend in a Play test, this does what Studio does there:
//! - capability-gated members raise Studio's own capability error
//!   ("The current thread cannot call 'X' (lacking capability InternalTest)"):
//!   RunService.FrameNumber/RunState, Stats' Harmony and per-category memory
//!   calls, ScriptContext coverage, AnalyticsService.GetDurationLoggerTimestamp,
//!   UniqueIdLookupService, CustomLog.
//! - switched-off features give Studio's message: CollectionService
//!   collections, ScriptService:ResolveModulePath, HttpRbxApiService,
//!   SavePlace on an unpublished place.
//! - AnalyticsService sends nothing (a Play test has no analytics backend)
//!   but checks its player argument as Studio does.
//! Logger objects are parentless instances of class Logger (Studio's are
//! plain Objects, so `typeof` says "Instance" here, not "Object").

#![allow(unused_imports, unused_variables)]

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use mlua::{Function, Lua, MultiValue, Table, Value};
use rbx_dom_weak::types::{Ref, Variant};

use crate::runtime::*;

#[path = "services_core.rs"]
mod core_members;
#[path = "services_encoding.rs"]
pub(crate) mod encoding;
#[path = "services_http.rs"]
mod http;
#[path = "services_reflect.rs"]
pub(crate) mod reflect;
#[path = "services_stream.rs"]
pub mod stream;
#[path = "services_gated.rs"]
mod gated;
#[path = "services_glb.rs"]
mod glb;

pub const METHODS: &[(&str, &str)] = &[
    ("IsPropertyModified", "Instance"),
    ("ResetPropertyToDefault", "Instance"),
    ("GetStyled", "Instance"),
    ("GetStyledPropertyChangedSignal", "Instance"),
    ("QueryDescendants", "Instance"),
    ("GetMessage", "DataModel"),
    ("GetRemoteBuildMode", "DataModel"),
    ("IsGearTypeAllowed", "DataModel"),
    ("DefineFastFlag", "DataModel"),
    ("DefineFastInt", "DataModel"),
    ("DefineFastString", "DataModel"),
    ("GetFastFlag", "DataModel"),
    ("GetFastInt", "DataModel"),
    ("GetFastString", "DataModel"),
    ("GetEngineFeature", "DataModel"),
    ("SetFlagVersion", "DataModel"),
    ("GetPlaySessionId", "DataModel"),
    ("AddCoreScriptLocal", "ScriptContext"),
    ("LoadLocalAsset", "InsertService"),
    ("GetLocalFileContents", "InsertService"),
    ("GetPlatform", "UserInputService"),
    ("GetNotificationTypeList", "GuiService"),
    ("GetUIScaleOptions", "GuiService"),
    // No native system-theme bridge yet; let CoreScripts choose their fallback.
    ("isSystemThemeAvailable", "SystemThemeService"),
    ("getSystemTheme", "SystemThemeService"),
    ("getSystemThemeAsync", "SystemThemeService"),
    ("setTheme", "SystemThemeService"),
    ("setClassicThemeActive", "SystemThemeService"),
    ("setAppIcon", "SystemThemeService"),
    // The hidden input-injection services (all members void; gated in the
    // dump, inert here — see the dispatch arm).
    ("Dump", "VirtualInputManager"),
    ("HandleGamepadAxisInput", "VirtualInputManager"),
    ("HandleGamepadButtonInput", "VirtualInputManager"),
    ("HandleGamepadConnect", "VirtualInputManager"),
    ("HandleGamepadDisconnect", "VirtualInputManager"),
    ("SendAccelerometerEvent", "VirtualInputManager"),
    ("SendGravityEvent", "VirtualInputManager"),
    ("SendGyroscopeEvent", "VirtualInputManager"),
    ("SendKeyEvent", "VirtualInputManager"),
    ("SendMouseButtonEvent", "VirtualInputManager"),
    ("SendMouseMoveDeltaEvent", "VirtualInputManager"),
    ("SendMouseMoveEvent", "VirtualInputManager"),
    ("SendMouseWheelEvent", "VirtualInputManager"),
    ("SendScroll", "VirtualInputManager"),
    ("SendTextInputCharacterEvent", "VirtualInputManager"),
    ("SendTouchEvent", "VirtualInputManager"),
    ("SetInputTypesToIgnore", "VirtualInputManager"),
    ("StartPlaying", "VirtualInputManager"),
    ("StartPlayingJSON", "VirtualInputManager"),
    ("StartRecording", "VirtualInputManager"),
    ("StopPlaying", "VirtualInputManager"),
    ("StopRecording", "VirtualInputManager"),
    ("sendRobloxEvent", "VirtualInputManager"),
    ("sendThemeChangeEvent", "VirtualInputManager"),
    ("WaitForInputEventsProcessed", "VirtualInputManager"),
    ("Button1Down", "VirtualUser"),
    ("Button1Up", "VirtualUser"),
    ("Button2Down", "VirtualUser"),
    ("Button2Up", "VirtualUser"),
    ("CaptureController", "VirtualUser"),
    ("ClickButton1", "VirtualUser"),
    ("ClickButton2", "VirtualUser"),
    ("MoveMouse", "VirtualUser"),
    ("SetKeyDown", "VirtualUser"),
    ("SetKeyUp", "VirtualUser"),
    ("StartRecording", "VirtualUser"),
    ("StopRecording", "VirtualUser"),
    ("TypeKey", "VirtualUser"),
    // ChangeHistoryService: wired to doc_history's chs_* engine.
    ("FinishRecording", "ChangeHistoryService"),
    ("GetCanRedo", "ChangeHistoryService"),
    ("GetCanUndo", "ChangeHistoryService"),
    ("IsRecordingInProgress", "ChangeHistoryService"),
    ("Redo", "ChangeHistoryService"),
    ("ResetWaypoints", "ChangeHistoryService"),
    ("SetEnabled", "ChangeHistoryService"),
    ("SetWaypoint", "ChangeHistoryService"),
    ("TryBeginRecording", "ChangeHistoryService"),
    ("Undo", "ChangeHistoryService"),
    ("RegisterSetCore", "StarterGui"),
    ("RegisterGetCore", "StarterGui"),
    ("GetRobloxVersion", "RunService"),
    ("GetCoreScriptVersion", "RunService"),
    ("SetRobloxGuiFocused", "RunService"),
    ("GetRobloxGuiFocused", "RunService"),
    // IXPService
    ("ClearCreatorLayers", "IXPService"),
    ("ClearUserLayers", "IXPService"),
    ("GetBrowserTrackerLayerLoadingStatus", "IXPService"),
    ("GetBrowserTrackerLayerVariables", "IXPService"),
    ("GetBrowserTrackerStatusForLayer", "IXPService"),
    ("GetCreatorLayerLoadingStatus", "IXPService"),
    ("GetCreatorLayerVariables", "IXPService"),
    ("GetCreatorStatusForLayer", "IXPService"),
    ("GetRegisteredCreatorLayersToStatus", "IXPService"),
    ("GetRegisteredUserLayersToStatus", "IXPService"),
    ("GetUserLayerLoadingStatus", "IXPService"),
    ("GetUserLayerVariables", "IXPService"),
    ("GetUserStatusForLayer", "IXPService"),
    ("InitializeCreatorLayers", "IXPService"),
    ("InitializeUserLayers", "IXPService"),
    ("LogBrowserTrackerLayerExposure", "IXPService"),
    ("LogCreatorLayerExposure", "IXPService"),
    ("LogFlagLinkedUserLayerExposure", "IXPService"),
    ("LogUserLayerExposure", "IXPService"),
    ("RegisterCreatorLayers", "IXPService"),
    ("RegisterUserLayers", "IXPService"),
    // MemStorageService
    ("Bind", "MemStorageService"),
    ("BindAndFire", "MemStorageService"),
    ("Call", "MemStorageService"),
    ("Fire", "MemStorageService"),
    ("GetItem", "MemStorageService"),
    ("HasItem", "MemStorageService"),
    ("RemoveItem", "MemStorageService"),
    ("SetItem", "MemStorageService"),
    ("Disconnect", "MemStorageConnection"),
    // RbxAnalyticsService
    ("AddGlobalPointsField", "RbxAnalyticsService"),
    ("AddGlobalPointsTag", "RbxAnalyticsService"),
    ("DEPRECATED_TrackEvent", "RbxAnalyticsService"),
    ("DEPRECATED_TrackEventWithArgs", "RbxAnalyticsService"),
    ("GetClientId", "RbxAnalyticsService"),
    ("GetPlaySessionId", "RbxAnalyticsService"),
    ("GetSessionId", "RbxAnalyticsService"),
    ("ReleaseRBXEventStream", "RbxAnalyticsService"),
    ("RemoveGlobalPointsField", "RbxAnalyticsService"),
    ("RemoveGlobalPointsTag", "RbxAnalyticsService"),
    ("ReportCounter", "RbxAnalyticsService"),
    ("ReportInfluxSeries", "RbxAnalyticsService"),
    ("ReportStats", "RbxAnalyticsService"),
    ("ReportToDiagByCountryCode", "RbxAnalyticsService"),
    ("SendEventDeferred", "RbxAnalyticsService"),
    ("SendEventImmediately", "RbxAnalyticsService"),
    ("SetRBXEvent", "RbxAnalyticsService"),
    ("SetRBXEventStream", "RbxAnalyticsService"),
    ("TrackEvent", "RbxAnalyticsService"),
    ("TrackEventWithArgs", "RbxAnalyticsService"),
    ("UpdateHeartbeatObject", "RbxAnalyticsService"),
    // SessionService
    ("AcquireContextFocus", "SessionService"),
    ("GenerateSessionInfoString", "SessionService"),
    ("GetBreadcrumbs", "SessionService"),
    ("GetCreatedTimestampUtcMs", "SessionService"),
    ("GetHistory", "SessionService"),
    ("GetMetadata", "SessionService"),
    ("GetRootSID", "SessionService"),
    ("GetSessionID", "SessionService"),
    ("GetSessionTag", "SessionService"),
    ("IsContextFocused", "SessionService"),
    ("ReleaseContextFocus", "SessionService"),
    ("RemoveMetadata", "SessionService"),
    ("RemoveSession", "SessionService"),
    ("RemoveSessionsWithMetadataKey", "SessionService"),
    ("ReplaceSession", "SessionService"),
    ("SessionExists", "SessionService"),
    ("SetMetadata", "SessionService"),
    ("SetSession", "SessionService"),
    // ExperienceService
    ("ConsumePendingExperienceLeaveWithReason", "ExperienceService"),
    ("ExecuteCrossExperienceCall", "ExperienceService"),
    ("GetFollowUserId", "ExperienceService"),
    ("GetPendingJoinAttempt", "ExperienceService"),
    ("GetPlaceJoinState", "ExperienceService"),
    ("GetQueuePosition", "ExperienceService"),
    ("IsInExperience", "ExperienceService"),
    ("LaunchExperience", "ExperienceService"),
    ("LaunchExperienceFromSource", "ExperienceService"),
    ("LaunchExperienceFromSourceWithCallback", "ExperienceService"),
    ("LeaveExperienceWithReason", "ExperienceService"),
    ("RegisterForExperienceJoin", "ExperienceService"),
    ("RegisterForExperienceLeave", "ExperienceService"),
    ("StartCrossExperience", "ExperienceService"),
    ("StopCrossExperience", "ExperienceService"),
    // AppUpdateService
    ("CheckForUpdate", "AppUpdateService"),
    ("CanPerformBinaryUpdate", "AppUpdateService"),
    // ScriptProfilerService (the Developer Console's Script Profiler tab)
    ("ClientStart", "ScriptProfilerService"),
    ("ClientStop", "ScriptProfilerService"),
    ("ClientRequestData", "ScriptProfilerService"),
    ("ServerStart", "ScriptProfilerService"),
    ("ServerStop", "ScriptProfilerService"),
    ("ServerRequestData", "ScriptProfilerService"),
    ("DeserializeJSON", "ScriptProfilerService"),
    // PolicyService / SafetyService / PermissionsService / UserGameSettings
    ("GetPolicyInfoForServerRobloxOnlyAsync", "PolicyService"),
    ("DecodeAvatarMovementProto", "SafetyService"),
    ("ReportBuildUIClose", "SafetyService"),
    ("ReportBuildUIOpen", "SafetyService"),
    ("ReportCapturesUIClose", "SafetyService"),
    ("ReportCapturesUIOpen", "SafetyService"),
    ("ReportChatLineReportingClose", "SafetyService"),
    ("ReportChatLineReportingOpen", "SafetyService"),
    ("ReportChatSuspensionDialogClose", "SafetyService"),
    ("ReportChatSuspensionDialogOpen", "SafetyService"),
    ("ReportMenuTabClose", "SafetyService"),
    ("ReportMenuTabOpen", "SafetyService"),
    ("ReportPartyChatWindowClose", "SafetyService"),
    ("ReportPartyChatWindowOpen", "SafetyService"),
    ("TakeScreenshot", "SafetyService"),
    ("GetIsThirdPartyAssetAllowed", "PermissionsService"),
    ("GetIsThirdPartyPurchaseAllowed", "PermissionsService"),
    ("GetIsThirdPartyTeleportAllowed", "PermissionsService"),
    ("GetPermissions", "PermissionsService"),
    ("SetPermissions", "PermissionsService"),
    ("GetDefaultFramerateCap", "UserGameSettings"),
    ("GetTutorialState", "UserGameSettings"),
    ("ResetOnboardingCompleted", "UserGameSettings"),
    ("SetTutorialState", "UserGameSettings"),
    // ThirdPartyUserService
    ("GetUserPlatformName", "ThirdPartyUserService"),
    ("GetVoiceChatRestrictionStatus", "ThirdPartyUserService"),
    ("HaveActiveUser", "ThirdPartyUserService"),
    ("IsAccountSwitchingSupported", "ThirdPartyUserService"),
    ("IsChatRestrictionSupported", "ThirdPartyUserService"),
    ("IsSingleSignOnSupported", "ThirdPartyUserService"),
    ("ShowAccountPicker", "ThirdPartyUserService"),
    // NotificationService
    ("ActionEnabled", "NotificationService"),
    ("ActionTaken", "NotificationService"),
    ("CancelAllNotification", "NotificationService"),
    ("CancelNotification", "NotificationService"),
    ("ScheduleNotification", "NotificationService"),
    ("SubscribeToRccEventNamespace", "NotificationService"),
    ("SubscribeToTopic", "NotificationService"),
    ("SwitchedToAppShellFeature", "NotificationService"),
    ("UnsubscribeFromTopic", "NotificationService"),
    ("GetScheduledNotifications", "NotificationService"),
    // AdService CoreScript members
    ("GetAdTeleportInfo", "AdService"),
    ("GetReportAdInfo", "AdService"),
    ("GetUniversalAppAdsEligibility", "AdService"),
    ("HandleWhyThisAdClicked", "AdService"),
    ("HideEudsaDisclosure", "AdService"),
    ("IsAdLoaded", "AdService"),
    ("OnDemandVideoCompleteFromUI", "AdService"),
    ("ReturnToPublisherExperience", "AdService"),
    ("SetAdGuiInteractivityHandlerInitialized", "AdService"),
    ("SubmitAdNotification", "AdService"),
    ("GetAdAvailabilityNowForUniverseAsync", "AdService"),
    // AchievementService
    ("IsAvailable", "AchievementService"),
    ("GrantAchievement", "AchievementService"),
    ("HasAchieved", "AchievementService"),
    // Animator CoreScript members
    ("GetPlayingAnimationTracksCoreScript", "Animator"),
    ("LoadAnimationCoreScript", "Animator"),
    ("StepAnimationsInternal", "Animator"),
    ("SynchronizeWith", "Animator"),
    // CaptureService CoreScript members
    ("CanCaptureVideo", "CaptureService"),
    ("DeleteCapture", "CaptureService"),
    ("DeleteVideoCapture", "CaptureService"),
    ("GetScreenshotCaptureObject", "CaptureService"),
    ("IsCapturingVideo", "CaptureService"),
    ("OnCaptureBegan", "CaptureService"),
    ("OnCaptureEnded", "CaptureService"),
    ("OnCaptureObjectShared", "CaptureService"),
    ("OnCapturePermissionsPromptFinished", "CaptureService"),
    ("OnCaptureShared", "CaptureService"),
    ("OnSavePromptFinished", "CaptureService"),
    ("OnSharePromptFinished", "CaptureService"),
    ("OnVideoCaptureShared", "CaptureService"),
    ("PreCaptureShared", "CaptureService"),
    ("PreVideoCaptureShared", "CaptureService"),
    ("RetrieveCaptures", "CaptureService"),
    ("SaveCaptureObjectToExternalStorage", "CaptureService"),
    ("SaveCaptureToExternalStorage", "CaptureService"),
    ("SaveScreenshotCapture", "CaptureService"),
    ("SaveVideoCaptureToExternalStorage", "CaptureService"),
    ("StopVideoCaptureForMCP", "CaptureService"),
    ("StopVideoCaptureInternal", "CaptureService"),
    ("UploadCaptureAndPostMoment", "CaptureService"),
    ("CheckMomentTextStatusAsync", "CaptureService"),
    ("CheckUploadCaptureStatusForSupportTicketAsync", "CaptureService"),
    ("CreatePostAsync", "CaptureService"),
    ("DeleteCapturesAsync", "CaptureService"),
    ("DeleteVideoCaptureAsync", "CaptureService"),
    ("GenerateMomentTextAsync", "CaptureService"),
    ("GetCaptureFilePathAsync", "CaptureService"),
    ("GetCaptureSizeAsync", "CaptureService"),
    ("GetCaptureStorageSizeAsync", "CaptureService"),
    ("GetCaptureUploadDataAsync", "CaptureService"),
    ("SaveCapturesToExternalStorageAsync", "CaptureService"),
    ("StartUploadCaptureForSupportTicketAsync", "CaptureService"),
    ("StartVideoCaptureForMCPAsync", "CaptureService"),
    ("StartVideoCaptureInternalAsync", "CaptureService"),
    ("UploadPostAsync", "CaptureService"),
    // HttpService / HttpRequest CoreScript members
    ("RequestInternal", "HttpService"),
    ("GetHttpEnabled", "HttpService"),
    ("SetHttpEnabled", "HttpService"),
    ("GetUserAgent", "HttpService"),
    ("JSONDecodeAsync", "HttpService"),
    ("JSONEncodeAsync", "HttpService"),
    ("Start", "HttpRequest"),
    ("Cancel", "HttpRequest"),
    // TextService measurement
    ("GetTextSize", "TextService"),
    ("GetTextBoundsAsync", "TextService"),
    ("GetTextSizeOffsetAsync", "TextService"),
    // DataModel / AvatarEditorService / GenericChallengeService CoreScript members
    ("OpenScreenshotsFolder", "DataModel"),
    ("BustAvatarFetchCache", "AvatarEditorService"),
    ("NoPromptApplyProfileConfiguration", "AvatarEditorService"),
    ("NoPromptCreateOutfit", "AvatarEditorService"),
    ("NoPromptDeleteOutfit", "AvatarEditorService"),
    ("NoPromptRenameOutfit", "AvatarEditorService"),
    ("NoPromptSaveAvatar", "AvatarEditorService"),
    ("NoPromptSaveAvatarThumbnailCustomization", "AvatarEditorService"),
    ("NoPromptSetFavorite", "AvatarEditorService"),
    ("NoPromptUpdateOutfit", "AvatarEditorService"),
    ("PerformCreateOutfitWithDescription", "AvatarEditorService"),
    ("PerformDeleteOutfit", "AvatarEditorService"),
    ("PerformRenameOutfit", "AvatarEditorService"),
    ("PerformSaveAvatarWithDescription", "AvatarEditorService"),
    ("PerformSetFavorite", "AvatarEditorService"),
    ("PerformUpdateOutfit", "AvatarEditorService"),
    ("SetAllowInventoryReadAccess", "AvatarEditorService"),
    ("SignalCreateOutfitFailed", "AvatarEditorService"),
    ("SignalCreateOutfitPermissionDenied", "AvatarEditorService"),
    ("SignalDeleteOutfitFailed", "AvatarEditorService"),
    ("SignalDeleteOutfitPermissionDenied", "AvatarEditorService"),
    ("SignalRenameOutfitFailed", "AvatarEditorService"),
    ("SignalRenameOutfitPermissionDenied", "AvatarEditorService"),
    ("SignalSaveAvatarFailed", "AvatarEditorService"),
    ("SignalSaveAvatarPermissionDenied", "AvatarEditorService"),
    ("SignalSetFavoriteFailed", "AvatarEditorService"),
    ("SignalSetFavoritePermissionDenied", "AvatarEditorService"),
    ("SignalUpdateOutfitFailed", "AvatarEditorService"),
    ("SignalUpdateOutfitPermissionDenied", "AvatarEditorService"),
    ("refreshAvatarThumbnails", "AvatarEditorService"),
    ("SignalChallengeAbandoned", "GenericChallengeService"),
    ("SignalChallengeCompleted", "GenericChallengeService"),
    ("SignalChallengeInvalidated", "GenericChallengeService"),
    ("SignalChallengeLoaded", "GenericChallengeService"),
    ("SignalChallengeRequired", "GenericChallengeService"),
    // AvatarChatService / VideoCaptureService / CoreGui / EventIngestService / SocialService / GroupService / AvatarCreationService / MarketplaceService
    ("DebugCounterGet", "AvatarChatService"),
    ("EnableVoice", "AvatarChatService"),
    ("IsEnabled", "AvatarChatService"),
    ("IsPlaceEnabled", "AvatarChatService"),
    ("IsUniverseEnabled", "AvatarChatService"),
    ("PollClientFeatures", "AvatarChatService"),
    ("PollServerFeatures", "AvatarChatService"),
    ("deviceMeetsRequirementsForFeature", "AvatarChatService"),
    ("GetClientFeaturesAsync", "AvatarChatService"),
    ("GetServerFeaturesAsync", "AvatarChatService"),
    ("GetCameraDevices", "VideoCaptureService"),
    ("SetUserGuiRendering", "CoreGui"),
    ("TakeScreenshot", "CoreGui"),
    ("ToggleRecording", "CoreGui"),
    ("SendEventDeferred", "EventIngestService"),
    ("SendEventImmediately", "EventIngestService"),
    ("SetRBXEvent", "EventIngestService"),
    ("SetRBXEventStream", "EventIngestService"),
    ("InvokeGameInvitePromptClosed", "SocialService"),
    ("InvokeIrisInvite", "SocialService"),
    ("InvokeIrisInvitePromptClosed", "SocialService"),
    ("InvokeShareSheetClosed", "SocialService"),
    ("PromptRsvpToEventCompleted", "SocialService"),
    ("SignalFeedbackSubmissionCompleted", "SocialService"),
    ("SignalFeedbackSubmissionPermissionDenied", "SocialService"),
    ("UpdatePlayerPartyData", "SocialService"),
    ("PromptJoinCompleted", "GroupService"),
    ("DeserializeAvatarModel", "AvatarCreationService"),
    ("HandleSelfieConsentResult", "AvatarCreationService"),
    ("HandleSelfieQRResult", "AvatarCreationService"),
    ("CreateCageMeshPartsWithScaleForExportAsync", "AvatarCreationService"),
    ("ClearProductInfoCaches", "MarketplaceService"),
    ("IsPurchaseSimulated", "MarketplaceService"),
    ("PlayerCanMakePurchases", "MarketplaceService"),
    ("PrepareCollectiblesPurchase", "MarketplaceService"),
    ("PromptCollectiblesPurchase", "MarketplaceService"),
    ("PromptNativePurchase", "MarketplaceService"),
    ("PromptNativePurchaseWithLocalPlayer", "MarketplaceService"),
    ("PromptNativePurchaseWithLocalPlayerWithPaymentSessionId", "MarketplaceService"),
    ("PromptNativePurchaseWithPaymentSessionId", "MarketplaceService"),
    ("PromptRobloxPurchase", "MarketplaceService"),
    ("PromptThirdPartyPurchase", "MarketplaceService"),
    ("RedeemGamePassFreeTrial", "MarketplaceService"),
    ("RefreshBulkPurchase", "MarketplaceService"),
    ("ReportAssetSale", "MarketplaceService"),
    ("ReportRobuxUpsellStarted", "MarketplaceService"),
    ("SignalAssetTypePurchased", "MarketplaceService"),
    ("SignalCheckPlayerHasRobloxSubscription", "MarketplaceService"),
    ("SignalClientPurchaseSuccess", "MarketplaceService"),
    ("SignalMockPurchasePremium", "MarketplaceService"),
    ("SignalMockPurchaseRobloxSubscription", "MarketplaceService"),
    ("SignalPromptBulkPurchaseFinished", "MarketplaceService"),
    ("SignalPromptBundlePurchaseFinished", "MarketplaceService"),
    ("SignalPromptGamePassPurchaseFinished", "MarketplaceService"),
    ("SignalPromptPremiumPurchaseFinished", "MarketplaceService"),
    ("SignalPromptProductPurchaseFinished", "MarketplaceService"),
    ("SignalPromptPurchaseFinished", "MarketplaceService"),
    ("SignalPromptRobloxSubscriptionPurchaseFinished", "MarketplaceService"),
    ("SignalPromptSubscriptionPurchaseFinished", "MarketplaceService"),
    ("SignalRobuxTransferCompleted", "MarketplaceService"),
    ("SignalServerLuaDialogClosed", "MarketplaceService"),
    ("SignalUserSubscriptionStatusChanged", "MarketplaceService"),
    ("GetAvailableSubscriptionProductsAsync", "MarketplaceService"),
    ("GetRobuxBalance", "MarketplaceService"),
    ("GetSubscriptionPurchaseInfoAsync", "MarketplaceService"),
    ("GetUserSubscriptionDetailsInternalAsync", "MarketplaceService"),
    ("PerformBulkPurchase", "MarketplaceService"),
    ("PerformCancelSubscription", "MarketplaceService"),
    ("PerformPurchase", "MarketplaceService"),
    ("PerformPurchaseV2", "MarketplaceService"),
    ("PerformSubscriptionPurchase", "MarketplaceService"),
    ("PerformSubscriptionPurchaseV2", "MarketplaceService"),
    ("PerformSubscriptionPurchaseV3Async", "MarketplaceService"),
    ("PerformSubscriptionPurchaseWithRobuxAsync", "MarketplaceService"),
    // PlayerScripts / TelemetryService CoreScript members
    ("GetRegisteredComputerCameraMovementModes", "PlayerScripts"),
    ("GetRegisteredComputerMovementModes", "PlayerScripts"),
    ("GetRegisteredTouchCameraMovementModes", "PlayerScripts"),
    ("GetRegisteredTouchMovementModes", "PlayerScripts"),
    ("LogCounter", "TelemetryService"),
    ("LogDurationEvent", "TelemetryService"),
    ("LogDurationEventWithTimestamp", "TelemetryService"),
    ("LogEvent", "TelemetryService"),
    ("LogStat", "TelemetryService"),
    ("AcquireFocus", "AudioFocusService"),
    ("GetFocusedContextId", "AudioFocusService"),
    ("GetRegisteredContexts", "AudioFocusService"),
    ("RegisterContextIdFromLua", "AudioFocusService"),
    ("RequestFocus", "AudioFocusService"),
    ("GetInputDevice", "SoundService"),
    ("GetInputDevices", "SoundService"),
    ("GetOutputDevice", "SoundService"),
    ("GetOutputDevices", "SoundService"),
    ("SetOutputDevice", "SoundService"),
    ("GetRecordingDevices", "SoundService"),
    ("SetRecordingDevice", "SoundService"),
    ("SetSoundEnabled", "SoundService"),
    ("GetAudioApiByDefault", "SoundService"),
    ("SetAudioApiByDefault", "SoundService"),
    ("GetPeakLevel", "SoundService"),
    ("GetListenerWorldCFrame", "SoundService"),
    ("GetAudioInstances", "SoundService"),
    ("GetSoundMemoryData", "SoundService"),
    ("GetIsMaterialActionAsToolEnabled", "MaterialService"),
    ("GetMaterialOverrideChanged", "MaterialService"),
    ("GetOverrideStatus", "MaterialService"),
    ("SetCurrentMaterial", "MaterialService"),
    ("ToggleMaterialFillToolEnabled", "MaterialService"),
    ("GetMaxQualityLevel", "RenderSettings"),
    ("GetMessageId", "MessageBusService"),
    ("GetProtocolMethodRequestMessageId", "MessageBusService"),
    ("GetProtocolMethodResponseMessageId", "MessageBusService"),
    ("Subscribe", "MessageBusService"),
    ("SubscribeToProtocolMethodRequest", "MessageBusService"),
    ("SubscribeToProtocolMethodResponse", "MessageBusService"),
    ("Publish", "MessageBusService"),
    ("GetLast", "MessageBusService"),
    ("Call", "MessageBusService"),
    ("PublishProtocolMethodRequest", "MessageBusService"),
    ("PublishProtocolMethodResponse", "MessageBusService"),
    ("SetRequestHandler", "MessageBusService"),
    ("MakeRequest", "MessageBusService"),
    ("Disconnect", "MessageBusConnection"),
    ("GetItem", "LocalStorageService"),
    ("SetItem", "LocalStorageService"),
    ("Flush", "LocalStorageService"),
    ("WhenLoaded", "LocalStorageService"),
    ("GetValue", "CookiesService"),
    ("SetValue", "CookiesService"),
    ("DeleteValue", "CookiesService"),
    ("GetContentMemoryData", "MeshContentProvider"),
    ("OnNotificationUpdateFromPlugin", "RibbonNotificationService"),
    ("HideNotification", "ToastNotificationService"),
    ("ShowNotification", "ToastNotificationService"),
    ("ClearUriScript", "ScriptEditorService"),
    ("DeregisterAutocompleteCallback", "ScriptEditorService"),
    ("DeregisterScriptAnalysisCallback", "ScriptEditorService"),
    ("FindScriptDocument", "ScriptEditorService"),
    ("ForceReloadSource", "ScriptEditorService"),
    ("GetActiveScriptDocument", "ScriptEditorService"),
    ("GetEditorSource", "ScriptEditorService"),
    ("GetScriptDocuments", "ScriptEditorService"),
    ("IsAutocompleteCallbackRegistered", "ScriptEditorService"),
    ("IsScriptAnalysisCallbackRegistered", "ScriptEditorService"),
    ("RegisterAutocompleteCallback", "ScriptEditorService"),
    ("RegisterScriptAnalysisCallback", "ScriptEditorService"),
    ("SetUriScript", "ScriptEditorService"),
    ("StripComments", "ScriptEditorService"),
    ("EditSourceAsyncWithRanges", "ScriptEditorService"),
    ("OpenScriptDocumentAsync", "ScriptEditorService"),
    ("OpenStringValueDocumentAsync", "ScriptEditorService"),
    ("OpenTemporaryDocumentAsync", "ScriptEditorService"),
    ("OpenTextDocumentAsync", "ScriptEditorService"),
    ("UpdateSourceAsync", "ScriptEditorService"),
    ("GetInternalUri", "ScriptDocument"),
    ("GetLine", "ScriptDocument"),
    ("GetLineCount", "ScriptDocument"),
    ("GetReadOnlyReasons", "ScriptDocument"),
    ("GetScript", "ScriptDocument"),
    ("GetSelectedText", "ScriptDocument"),
    ("GetSelection", "ScriptDocument"),
    ("GetSelectionEnd", "ScriptDocument"),
    ("GetSelectionStart", "ScriptDocument"),
    ("GetText", "ScriptDocument"),
    ("GetViewport", "ScriptDocument"),
    ("HasSelectedText", "ScriptDocument"),
    ("IsCommandBar", "ScriptDocument"),
    ("IsReadOnly", "ScriptDocument"),
    ("AddReadOnlyReasonsAsync", "ScriptDocument"),
    ("CloseAsync", "ScriptDocument"),
    ("EditTextAsync", "ScriptDocument"),
    ("ForceSetSelectionAsync", "ScriptDocument"),
    ("MultiEditTextAsync", "ScriptDocument"),
    ("RemoveReadOnlyReasonsAsync", "ScriptDocument"),
    ("RequestSetSelectionAsync", "ScriptDocument"),
    ("ReviewableTextEditsAsync", "ScriptDocument"),
    ("Add", "Selection"),
    ("AddFocusCallback", "Selection"),
    ("ClearTerrainSelectionHack", "Selection"),
    ("Get", "Selection"),
    ("Remove", "Selection"),
    ("Set", "Selection"),
    ("SetTerrainSelectionHack", "Selection"),
    ("SetTimeout", "ScriptContext"),
    ("BindToSimulation", "RunService"),
    ("BindToAnimation", "RunService"),
    ("GetPredictionStatus", "RunService"),
    ("IsResimulating", "RunService"),
    ("IsTeamCreateViewer", "RunService"),
    ("GetRobloxClientIxpEnrolledExperiments", "RunService"),
    ("SetPredictionMode", "RunService"),
    ("ClearOutput", "LogService"),
    ("ExecuteScript", "LogService"),
    ("GetHttpResultHistory", "LogService"),
    ("GetLogHistory", "LogService"),
    ("GetLogger", "LogService"),
    ("Info", "LogService"),
    ("Log", "LogService"),
    ("Output", "LogService"),
    ("RequestHttpResultApproved", "LogService"),
    ("RequestServerHttpResult", "LogService"),
    ("RequestServerOutput", "LogService"),
    ("Warn", "LogService"),
    ("RequestServerStats", "ClientReplicator"),
    ("GetLogger", "Logger"),
    ("Info", "Logger"),
    ("Log", "Logger"),
    ("Output", "Logger"),
    ("Warn", "Logger"),
    ("EnableCoverage", "ScriptContext"),
    ("GetCoverageStats", "ScriptContext"),
    ("GetBrowserTrackerId", "Stats"),
    ("GetHarmonyQualityLevel", "Stats"),
    ("GetMemoryCategoryNames", "Stats"),
    ("GetMemoryUsageMbAllCategories", "Stats"),
    ("GetMemoryUsageMbAllCategoriesFiltered", "Stats"),
    ("GetMemoryUsageMbFiltered", "Stats"),
    ("GetMemoryUsageMbForTag", "Stats"),
    ("GetTotalMemoryUsageMb", "Stats"),
    ("ResetHarmonyMemoryTarget", "Stats"),
    ("SetHarmonyMemoryTarget", "Stats"),
    ("GetValue", "StatsItem"),
    ("GetValueString", "StatsItem"),
    ("CreateCollection", "CollectionService"),
    ("GetCollection", "CollectionService"),
    ("GetCollections", "CollectionService"),
    ("SmoothDamp", "TweenService"),
    ("CreateWebStreamClient", "HttpService"),
    ("GetSecret", "HttpService"),
    ("Base64Decode", "EncodingService"),
    ("Base64Encode", "EncodingService"),
    ("CompressBuffer", "EncodingService"),
    ("ComputeBufferHash", "EncodingService"),
    ("ComputeStringHash", "EncodingService"),
    ("DecompressBuffer", "EncodingService"),
    ("GetDecompressedBufferSize", "EncodingService"),
    ("GetClass", "ReflectionService"),
    ("GetClasses", "ReflectionService"),
    ("GetEventsOfClass", "ReflectionService"),
    ("GetMethodsOfClass", "ReflectionService"),
    ("GetPropertiesOfClass", "ReflectionService"),
    ("FireCustomEvent", "AnalyticsService"),
    ("FireEvent", "AnalyticsService"),
    ("FireInGameEconomyEvent", "AnalyticsService"),
    ("FireLogEvent", "AnalyticsService"),
    ("FirePlayerProgressionEvent", "AnalyticsService"),
    ("GetDurationLoggerTimestamp", "AnalyticsService"),
    ("LogCustomEvent", "AnalyticsService"),
    ("LogEconomyEvent", "AnalyticsService"),
    ("LogFunnelStepEvent", "AnalyticsService"),
    ("LogJourneyEvent", "AnalyticsService"),
    ("LogOnboardingFunnelStepEvent", "AnalyticsService"),
    ("LogProgressionCompleteEvent", "AnalyticsService"),
    ("LogProgressionEvent", "AnalyticsService"),
    ("LogProgressionFailEvent", "AnalyticsService"),
    ("LogProgressionStartEvent", "AnalyticsService"),
    ("Close", "CustomLog"),
    ("GetLogPath", "CustomLog"),
    ("Open", "CustomLog"),
    ("WriteAppend", "CustomLog"),
    ("GetAttachedReceivers", "CustomEvent"),
    ("SetValue", "CustomEvent"),
    ("GetCurrentValue", "CustomEventReceiver"),
    ("IsUserFeatureEnabled", "UserSettings"),
    ("Reset", "UserSettings"),
    ("GetCameraYInvertValue", "UserGameSettings"),
    ("GetOnboardingCompleted", "UserGameSettings"),
    ("InFullScreen", "UserGameSettings"),
    ("InStudioMode", "UserGameSettings"),
    ("SetCameraYInvertVisible", "UserGameSettings"),
    ("SetGamepadCameraSensitivityVisible", "UserGameSettings"),
    ("SetOnboardingCompleted", "UserGameSettings"),
    ("GetFFlag", "GlobalSettings"),
    ("GetFVariable", "GlobalSettings"),
    ("ResolveModulePath", "ScriptService"),
    ("GetOrCreateUniqueIdRemoteCommand", "UniqueIdLookupService"),
    ("GetDataInRange", "MicroProfilerService"),
    ("GetDataSize", "MicroProfilerService"),
    ("ProcessCommand", "MicroProfilerService"),
    ("EndRemoteRomarkTest", "RomarkService"),
    ("SetPrimaryPart", "GeneratedFolder"),
    ("GetServiceVisibility", "ExplorerServiceVisibilityService"),
    ("GetPlayer", "NetworkReplicator"),
    ("EncryptStringForPlayerId", "NetworkServer"),
    // Studio declares IsA on Object: the non-Instance objects (Logger,
    // EditableImage…) have it too (Instances take the core one).
    ("IsA", "Object"),
    ("GetDocumentationUrl", "HttpRbxApiService"),
    ("Send", "WebStreamClient"),
    ("Close", "WebStreamClient"),
    ("DeviceAccessTokenAvailable", "AccountService"),
    ("DeviceIntegrityAvailable", "AccountService"),
    ("GetCredentialsHeaders", "AccountService"),
    ("GetDeviceAccessToken", "AccountService"),
    ("GetDeviceIntegrityToken", "AccountService"),
    ("GetDeviceIntegrityTokenYield", "AccountService"),
    ("MagicLogin", "AccountService"),
    ("BeginPlatformStorePurchase", "PlatformService"),
    ("Upper", "PlatformService"),
    ("AnswerCall", "FriendsCallingService"),
    ("EndCall", "FriendsCallingService"),
    ("ReceiveCall", "FriendsCallingService"),
    ("SetMuted", "FriendsCallingService"),
    ("SetVolume", "FriendsCallingService"),
    ("StartCall", "FriendsCallingService"),
    ("RegisterDisclosureButton", "AdService"),
    ("ShowRewardedVideoAdAtClientAsync", "AdService"),
    ("GetAnimationClip", "AnimationClipProvider"),
    ("GetAnimationClipById", "AnimationClipProvider"),
    ("GetAnimationNodeDefinition", "AnimationClipProvider"),
    ("GetAnimationNodeTypes", "AnimationClipProvider"),
    ("GetMemStats", "AnimationClipProvider"),
    ("CreateJob", "AnimationFromVideoCreatorService"),
    ("DownloadJobResult", "AnimationFromVideoCreatorService"),
    ("FullProcess", "AnimationFromVideoCreatorService"),
    ("GetJobStatus", "AnimationFromVideoCreatorService"),
    ("CreateAnimationByUploadingVideo", "AnimationFromVideoCreatorStudioService"),
    ("ImportVideoWithPrompt", "AnimationFromVideoCreatorStudioService"),
    ("IsAgeRestricted", "AnimationFromVideoCreatorStudioService"),
    ("CreateAnnotation", "AnnotationsService"),
    ("CreateOrUpdateChannelPreferenceAsync", "AnnotationsService"),
    ("CreateOrUpdatePlacePreference", "AnnotationsService"),
    ("CreateOrUpdatePlacePreferenceAsync", "AnnotationsService"),
    ("DeleteAnnotation", "AnnotationsService"),
    ("EditAnnotation", "AnnotationsService"),
    ("GetAnnotationThreads", "AnnotationsService"),
    ("GetChannelPreferenceAsync", "AnnotationsService"),
    ("GetPlacePreference", "AnnotationsService"),
    ("GetPlacePreferenceAsync", "AnnotationsService"),
    ("LoadAnnotationReplies", "AnnotationsService"),
    ("LoadAnnotations", "AnnotationsService"),
    ("LoadResolvedAnnotations", "AnnotationsService"),
    ("ResolveAnnotation", "AnnotationsService"),
    ("GetAppAgeSignalsAsync", "AppAgeSignalsService"),
    ("IsAvailable", "AppAgeSignalsService"),
    ("GetCurrentState", "AppLifecycleObserverService"),
    ("IsDidDetachSupported", "AppLifecycleObserverService"),
    ("TriggerOnLandingPageMount", "AppLifecycleObserverService"),
    ("TriggerOnLuaAppInteractive", "AppLifecycleObserverService"),
    ("TriggerOnLuaAppReadyToRender", "AppLifecycleObserverService"),
    ("TriggerOnPageMilestone", "AppLifecycleObserverService"),
    ("isAppRatingPromptAvailable", "AppRatingPromptService"),
    ("showAppRatingPrompt", "AppRatingPromptService"),
    ("GetProtocolLaunchUpdateName", "AppUpdateService"),
    ("GetProtocolLaunchUpdateType", "AppUpdateService"),
    ("PerformManagedUpdate", "AppUpdateService"),
    ("GetAllPresets", "AssetImportService"),
    ("GetFilesInDirAsync", "AssetImportService"),
    ("GetPreset", "AssetImportService"),
    ("PickFileWithPromptAsync", "AssetImportService"),
    ("PickImageFileWithPrompt", "AssetImportService"),
    ("PickMeshFileWithPrompt", "AssetImportService"),
    ("PickMultipleFilesWithPrompt", "AssetImportService"),
    ("RemovePreset", "AssetImportService"),
    ("SavePreset", "AssetImportService"),
    ("StartSessionWithPath", "AssetImportService"),
    ("StartSessionWithPathAsync", "AssetImportService"),
    ("StartSingleFileWatch", "AssetImportService"),
    ("StopSingleFileWatch", "AssetImportService"),
    ("AddNewPlace", "AssetManagerService"),
    ("CreateAlias", "AssetManagerService"),
    ("DeleteAlias", "AssetManagerService"),
    ("GetMeshIdFromAliasName", "AssetManagerService"),
    ("GetMeshIdFromAssetId", "AssetManagerService"),
    ("GetTextureIdFromAliasName", "AssetManagerService"),
    ("GetTextureIdFromAssetId", "AssetManagerService"),
    ("InsertAudio", "AssetManagerService"),
    ("InsertImage", "AssetManagerService"),
    ("InsertImages", "AssetManagerService"),
    ("InsertMesh", "AssetManagerService"),
    ("InsertMeshesWithLocation", "AssetManagerService"),
    ("InsertModel", "AssetManagerService"),
    ("InsertPackage", "AssetManagerService"),
    ("InsertVideo", "AssetManagerService"),
    ("OpenPlace", "AssetManagerService"),
    ("RemovePlace", "AssetManagerService"),
    ("RenameAlias", "AssetManagerService"),
    ("RenameModel", "AssetManagerService"),
    ("RenamePlace", "AssetManagerService"),
    ("ShowPackageDetails", "AssetManagerService"),
    ("UpdateAllPackages", "AssetManagerService"),
    ("ViewPackageOnWebsite", "AssetManagerService"),
    ("FetchAssetQualitySummaryFromGltfAsync", "AssetQualityService"),
    ("FetchAssetQualitySummaryFromJobIdAsync", "AssetQualityService"),
    ("FetchAssetQualityValidationEntriesFromModelsAsync", "AssetQualityService"),
    ("FetchAssetQualityValidationRawFromModelsAsync", "AssetQualityService"),
    ("FetchAssetQualityVisualizationDataFromUrlAsync", "AssetQualityService"),
    ("GenerateAssetQualityGltfFromInstanceAsync", "AssetQualityService"),
    ("DeserializeInstance", "AssetService"),
    ("GetCreatorAssetID", "AssetService"),
    ("GetOpaqueContentMetadataMap", "AssetService"),
    ("FindBinding", "AuroraScriptService"),
    ("FindBindings", "AuroraScriptService"),
    ("GetAllCollections", "AuroraScriptService"),
    ("GetLocalFrameId", "AuroraScriptService"),
    ("SendMessage", "AuroraScriptService"),
    ("getBehaviorObjects", "AuroraScriptService"),
    ("getBehaviors", "AuroraScriptService"),
    ("getBehaviorsForInstance", "AuroraScriptService"),
    ("getInstancesForBehavior", "AuroraScriptService"),
    ("GetPredictedInstances", "AuroraService"),
    ("GetRemoteWorldStepId", "AuroraService"),
    ("GetServerView", "AuroraService"),
    ("GetWorldStepId", "AuroraService"),
    ("IsInstancePredicted", "AuroraService"),
    ("PlayInputRecording", "AuroraService"),
    ("SetReplicationLag", "AuroraService"),
    ("ShowDebugVisualizer", "AuroraService"),
    ("StartInputRecording", "AuroraService"),
    ("StartPrediction", "AuroraService"),
    ("StepPhysics", "AuroraService"),
    ("StopInputRecording", "AuroraService"),
    ("StopPrediction", "AuroraService"),
    ("UpdateProperties", "AuroraService"),
    ("ImportFBXAnimationFromFilePathUserMayChooseModel", "AvatarImportService"),
    ("ImportFBXAnimationUserMayChooseModel", "AvatarImportService"),
    ("ImportFbxRigWithoutSceneLoad", "AvatarImportService"),
    ("ImportLoadedFBXAnimation", "AvatarImportService"),
    ("LoadRigAndDetectType", "AvatarImportService"),
    ("Discard", "AvatarSettings"),
    ("Publish", "AvatarSettings"),
    ("CloseBrowserWindow", "BrowserService"),
    ("CopyAuthCookieFromBrowserToEngine", "BrowserService"),
    ("EmitHybridEvent", "BrowserService"),
    ("ExecuteJavaScript", "BrowserService"),
    ("OpenBrowserWindow", "BrowserService"),
    ("OpenNativeOverlay", "BrowserService"),
    ("OpenWeChatAuthWindow", "BrowserService"),
    ("ReturnToJavaScript", "BrowserService"),
    ("SendCommand", "BrowserService"),
    ("IsAvailable", "BugReporterService"),
    ("LaunchBulkImport", "BulkImportService"),
    ("ShowBulkImportView", "BulkImportService"),
    ("AttachCallout", "CalloutService"),
    ("DefineCallout", "CalloutService"),
    ("DetachCalloutsByDefinitionId", "CalloutService"),
    ("Clear", "ClientStorageService"),
    ("GetItem", "ClientStorageService"),
    ("RemoveItem", "ClientStorageService"),
    ("SetItem", "ClientStorageService"),
    ("GetCollaboratorsList", "CollaboratorsService"),
    ("GetSelectionHighlightsEnabled", "CollaboratorsService"),
    ("MultiGetCanCollaborate", "CollaboratorsService"),
    ("RequestFlyToCollaborator", "CollaboratorsService"),
    ("ToggleSelectionHighlights", "CollaboratorsService"),
    ("ToggleTeamCreate", "CollaboratorsService"),
    ("PrepareCommerceProductPurchase", "CommerceService"),
    ("PromptCommerceProductPurchase", "CommerceService"),
    ("SignalPromptCommerceProductPurchaseFinished", "CommerceService"),
    ("IsNetworkStateAvailable", "ConnectivityService"),
    ("GetDependencyContentIds", "ContentProvider"),
    ("GetDetailedFailedRequests", "ContentProvider"),
    ("GetFailedRequests", "ContentProvider"),
    ("SetBaseUrl", "ContentProvider"),
    ("BindCoreActivate", "ContextActionService"),
    ("GetInputContexts", "ContextActionService"),
    ("GetInputSchemaKeyCodeTree", "ContextActionService"),
    ("UnbindCoreActivate", "ContextActionService"),
    ("GetScriptFilePath", "CoreScriptSyncService"),
    ("GetAssetInfoAsync", "CreatorStoreService"),
    ("GetCreatorStoreProductInfoAsync", "CreatorStoreService"),
    ("PerformCreatorStorePurchase", "CreatorStoreService"),
    ("IsWatchingScriptLine", "CrossDMScriptChangeListener"),
    ("StartWatchingScriptLine", "CrossDMScriptChangeListener"),
    ("GetLuaVersion", "DataModelPatchService"),
    ("GetPatch", "DataModelPatchService"),
    ("RegisterPatch", "DataModelPatchService"),
    ("UpdatePatch", "DataModelPatchService"),
    ("SetLegacyMaxItems", "Debris"),
    ("ConnectLocal", "DebuggerConnectionManager"),
    ("FocusConnection", "DebuggerConnectionManager"),
    ("GetAvailableConnection", "DebuggerConnectionManager"),
    ("GetConnectionById", "DebuggerConnectionManager"),
    ("EnableDebugging", "DebuggerManager"),
    ("EditBreakpoint", "DebuggerUIService"),
    ("EditWatch", "DebuggerUIService"),
    ("IsConnectionForPlayDataModel", "DebuggerUIService"),
    ("OpenExceptionMessagePopup", "DebuggerUIService"),
    ("OpenScriptAtLine", "DebuggerUIService"),
    ("Pause", "DebuggerUIService"),
    ("RemoveScriptLineMarkers", "DebuggerUIService"),
    ("Resume", "DebuggerUIService"),
    ("SetCurrentThreadId", "DebuggerUIService"),
    ("SetScriptLineMarker", "DebuggerUIService"),
    ("SetWatchExpressions", "DebuggerUIService"),
    ("CancelPrefetch", "DeferredAssetManagerService"),
    ("GetPrefetchDownloadStatus", "DeferredAssetManagerService"),
    ("ClearTokens", "DesignFoundationsService"),
    ("SetTokens", "DesignFoundationsService"),
    ("AcquireWakeLock", "DeviceDisplayService"),
    ("GetDeviceId", "DeviceIdService"),
    ("CommitEdits", "DraftsService"),
    ("DiscardEdits", "DraftsService"),
    ("GetDraftStatus", "DraftsService"),
    ("GetDrafts", "DraftsService"),
    ("GetEditors", "DraftsService"),
    ("RestoreScripts", "DraftsService"),
    ("ShowDiffsAgainstBase", "DraftsService"),
    ("ShowDiffsAgainstServer", "DraftsService"),
    ("ShowSourceDiffsAgainstCurrent", "DraftsService"),
    ("UpdateToLatestVersion", "DraftsService"),
    ("PrintHello", "ExampleV2Service"),
    ("ScopeCheckUIComplete", "ExperienceAuthService"),
    ("CanEnterCaptureMode", "ExperienceStateCaptureService"),
    ("ResetHighlight", "ExperienceStateCaptureService"),
    ("ToggleCaptureMode", "ExperienceStateCaptureService"),
    ("ExitPlayback", "ExperienceStateRecordingService"),
    ("GetCurrentPlaybackRestartFrames", "ExperienceStateRecordingService"),
    ("GetPlaybackCurrentFrame", "ExperienceStateRecordingService"),
    ("GetPlaybackMode", "ExperienceStateRecordingService"),
    ("LoadPlaybackAsync", "ExperienceStateRecordingService"),
    ("SetPlaybackFrame", "ExperienceStateRecordingService"),
    ("SetPlaybackMode", "ExperienceStateRecordingService"),
    ("SetPlaybackPercentage", "ExperienceStateRecordingService"),
    ("GetTrackerLodController", "FaceAnimatorService"),
    ("Init", "FaceAnimatorService"),
    ("IsStarted", "FaceAnimatorService"),
    ("Start", "FaceAnimatorService"),
    ("Step", "FaceAnimatorService"),
    ("Stop", "FaceAnimatorService"),
    ("InquiryAsync", "FacialAgeEstimationService"),
    ("IsAvailable", "FacialAgeEstimationService"),
    ("CheckOrRequestCameraPermission", "FacialAnimationRecordingService"),
    ("IsAgeRestricted", "FacialAnimationRecordingService"),
    ("GetStats", "FacialAnimationStreamingServiceV2"),
    ("IsAudioEnabled", "FacialAnimationStreamingServiceV2"),
    ("IsPlaceEnabled", "FacialAnimationStreamingServiceV2"),
    ("IsServerEnabled", "FacialAnimationStreamingServiceV2"),
    ("IsVideoEnabled", "FacialAnimationStreamingServiceV2"),
    ("ResolveStateForUser", "FacialAnimationStreamingServiceV2"),
    ("ListFilesInFolderAsync", "FileManagerService"),
    ("OpenFileInWebBrowser", "FileManagerService"),
    ("OpenFolder", "FileManagerService"),
    ("RevealFileInFolder", "FileManagerService"),
    ("GetPlatformFriends", "FriendService"),
    ("ExportMeshToGlbAsync", "GenerationService"),
    ("LoadModelFromGlbAsync", "GenerationService"),
    ("HashMeshAsync", "GeometryService"),
    ("TranscodeMesh", "GeometryService"),
    ("TranscodeModel", "GeometryService"),
    ("GetClosestVisibleDialogToPosition", "GuiService"),
    ("CreateWebStreamClientInternal", "HttpService"),
    ("RequestAccessTokenScopesAsync", "HttpService"),
    ("LoadAssetWithBytecodeAsync", "InsertService"),
    ("LoadAssetWithFormat", "InsertService"),
    ("LoadPackageAssetAsync", "InsertService"),
    ("CountChildren", "InstanceExtensionsService"),
    ("GetAllInstances", "InstanceFileSyncService"),
    ("GetStatus", "InstanceFileSyncService"),
    ("GetSyncedInstance", "InstanceFileSyncService"),
    ("GetSyncingCollaborators", "InstanceFileSyncService"),
    ("GetTooltip", "InstanceFileSyncService"),
    ("GetKeyframeSequence", "KeyframeSequenceProvider"),
    ("GetKeyframeSequenceById", "KeyframeSequenceProvider"),
    ("GetMemStats", "KeyframeSequenceProvider"),
    ("GetCapabilitiesUsedInPackageAsync", "LanguageService"),
    ("DetectUrl", "LinkingService"),
    ("GetAndClearLastPendingUrl", "LinkingService"),
    ("GetLastLuaUrl", "LinkingService"),
    ("IsUrlRegistered", "LinkingService"),
    ("OpenUrl", "LinkingService"),
    ("RegisterLuaUrl", "LinkingService"),
    ("StartLuaUrlDelivery", "LinkingService"),
    ("StopLuaUrlDelivery", "LinkingService"),
    ("SupportsSwitchToSettingsApp", "LinkingService"),
    ("SwitchToSettingsApp", "LinkingService"),
    ("PromptDownloadGameTableToCSV", "LocalizationService"),
    ("PromptExportToCSVs", "LocalizationService"),
    ("PromptImportFromCSVs", "LocalizationService"),
    ("PromptUploadCSVToGameTable", "LocalizationService"),
    ("ReportLog", "LogReporterService"),
    ("ReportMultipleLogs", "LogReporterService"),
    ("SubmitStratusBugReport", "LogReporterService"),
    ("Logout", "LoginService"),
    ("PromptLogin", "LoginService"),
    ("CreateExpression", "LuauExpressionService"),
    ("PromptBulkPurchase", "MarketplaceService"),
    ("GenerateMaterialVariantsAsync", "MaterialGenerationService"),
    ("AddBreakpoint", "MetaBreakpointManager"),
    ("GetBreakpointById", "MetaBreakpointManager"),
    ("RemoveBreakpointById", "MetaBreakpointManager"),
    ("ClearSessionId", "OmniRecommendationsService"),
    ("GetSessionId", "OmniRecommendationsService"),
    ("MakeRequest", "OmniRecommendationsService"),
    ("RegisterOpenCloud", "OpenCloudService"),
    ("RegistrationComplete", "OpenCloudService"),
    ("GetOverrides", "PackageService"),
    ("UpdateAsync", "PackageService"),
    ("ConvertToMockPackage", "PackageUIService"),
    ("ConvertToPackageAsync", "PackageUIService"),
    ("ConvertToPackageClosedCallback", "PackageUIService"),
    ("ConvertToPackageUpload", "PackageUIService"),
    ("GetPackageInfo", "PackageUIService"),
    ("PublishPackage", "PackageUIService"),
    ("SetPackageVersion", "PackageUIService"),
    ("CreateNewParty", "PartyEmulatorService"),
    ("DeleteParty", "PartyEmulatorService"),
    ("GetEmulatedPartyAsync", "PartyEmulatorService"),
    ("GetEmulatedPartyConfiguration", "PartyEmulatorService"),
    ("GetIsEmulationEnabled", "PartyEmulatorService"),
    ("OnTestPlayerCountChanged", "PartyEmulatorService"),
    ("SetIsEmulationEnabled", "PartyEmulatorService"),
    ("SetPlayerPartyId", "PartyEmulatorService"),
    ("applyPartyIdToPlayer", "PartyEmulatorService"),
    ("IsCrossExperienceLaunchFeasible", "PerformanceControlService"),
    ("IkSolve", "PhysicsService"),
    ("LocalIkSolve", "PhysicsService"),
    ("IsAvailable", "PinShortcutService"),
    ("PinExperience", "PinShortcutService"),
    ("StartPlaySolo", "PlacesService"),
    ("StopPlaySolo", "PlacesService"),
    ("GetUserDataAsync", "PlatformCloudStorageService"),
    ("IsUserDataAvailable", "PlatformCloudStorageService"),
    ("SetUserDataAsync", "PlatformCloudStorageService"),
    ("GetPartyMembers", "PlatformFriendsService"),
    ("IsInviteFriendsEnabled", "PlatformFriendsService"),
    ("IsProfileEnabled", "PlatformFriendsService"),
    ("ShowInviteFriendsUI", "PlatformFriendsService"),
    ("ShowProfile", "PlatformFriendsService"),
    ("GetEmulatedPolicyInfo", "PlayerEmulatorService"),
    ("RegionCodeWillHaveAutomaticNonCustomPolicies", "PlayerEmulatorService"),
    ("SetEmulatedPolicyInfo", "PlayerEmulatorService"),
    ("GetDeviceCameraCFrameForSelfView", "PlayerViewService"),
    ("OnCameraCFrameReplicationRequest", "PlayerViewService"),
    ("UpdateDeviceCFrame", "PlayerViewService"),
    ("CreateLocalPlayer", "Players"),
    ("CreateThumbnailPlayer", "Players"),
    ("ResetLocalPlayer", "Players"),
    ("CanHaveConnectionType", "PluginConnectionService"),
    ("GetPluginConnectionsOfType", "PluginConnectionService"),
    ("GetOTAPluginVersion", "PluginManagementService"),
    ("SetAutoUpdate", "PluginManagementService"),
    ("GetPluginPolicy", "PluginPolicyService"),
    ("GetSnapshot", "PopLatencyService"),
    ("IsEnabled", "PopLatencyService"),
    ("PublishDescendantAssets", "PublishService"),
    ("GetPropertyNames", "ReflectionService"),
    ("GetStyledPropertyNames", "ReflectionService"),
    ("ExecuteCommand", "RemoteCommandService"),
    ("ExecuteCommandAsync", "RemoteCommandService"),
    ("ClearCache", "RequestOrchestratorService"),
    ("GetBatchWindowDelayMax", "RequestOrchestratorService"),
    ("GetBatchWindowDelayMin", "RequestOrchestratorService"),
    ("GetRegisteredOrchestrators", "RequestOrchestratorService"),
    ("GetResponseDelayMax", "RequestOrchestratorService"),
    ("GetResponseDelayMin", "RequestOrchestratorService"),
    ("SetBatchWindowDelay", "RequestOrchestratorService"),
    ("SetResponseDelay", "RequestOrchestratorService"),
    ("GetControlAndVariantRolloutFlags", "RunService"),
    ("GetPhysicsStepId", "RunService"),
    ("GetRobloxClientChannel", "RunService"),
    ("GetTotalScriptPlusExecutionTime", "RunService"),
    ("Pause", "RunService"),
    ("Reset", "RunService"),
    ("Run", "RunService"),
    ("Set3dRenderingEnabled", "RunService"),
    ("Stop", "RunService"),
    ("getThrottleFramerateEnabled", "RunService"),
    ("setThrottleFramerateEnabled", "RunService"),
    ("CompressLuaApp", "ScriptContext"),
    ("GetLuauHeapInstanceReferenceReport", "ScriptContext"),
    ("GetLuauHeapMemoryReport", "ScriptContext"),
    ("ReportLuaRequireCount", "ScriptContext"),
    ("AddBreakpoint", "ScriptDebuggerService"),
    ("ClearBreakpoints", "ScriptDebuggerService"),
    ("Evaluate", "ScriptDebuggerService"),
    ("GetRootVariables", "ScriptDebuggerService"),
    ("GetStackTrace", "ScriptDebuggerService"),
    ("GetThreads", "ScriptDebuggerService"),
    ("GetVariables", "ScriptDebuggerService"),
    ("Pause", "ScriptDebuggerService"),
    ("RemoveBreakpoint", "ScriptDebuggerService"),
    ("SetExceptionBreakMode", "ScriptDebuggerService"),
    ("SaveScriptProfilingData", "ScriptProfilerService"),
    ("GetSourceContainerByScriptGuid", "ScriptRegistrationService"),
    ("SetServiceVisibilityPreference", "ServiceVisibilityService"),
    ("GetContentMemoryData", "SlimContentProvider"),
    ("GetAvailableTintModes", "SlimDebugSettings"),
    ("GetTintMode", "SlimDebugSettings"),
    ("SetTintMode", "SlimDebugSettings"),
    ("Cancel", "SmoothVoxelsUpgraderService"),
    ("Start", "SmoothVoxelsUpgraderService"),
    ("BeginRecording", "SoundService"),
    ("EndRecording", "SoundService"),
    ("InsertAsset", "SoundService"),
    ("OpenAttenuationCurveEditor", "SoundService"),
    ("OpenDirectionalCurveEditor", "SoundService"),
    ("generateTempUrlInContentProvider", "StartPageService"),
    ("getDaysSinceFirstUserLogin", "StartPageService"),
    ("getLocalGamesFromRegistry", "StartPageService"),
    ("getRecentAPIGamesFromRegistry", "StartPageService"),
    ("getTempUrlInContentProvider", "StartPageService"),
    ("isTutorialBannerClosed", "StartPageService"),
    ("isTutorialPopupClosed", "StartPageService"),
    ("openLink", "StartPageService"),
    ("openLocalFile", "StartPageService"),
    ("openPlace", "StartPageService"),
    ("removeAPIGameFromRegistry", "StartPageService"),
    ("removeLocalFileFromRegistry", "StartPageService"),
    ("setTutorialBannerClosed", "StartPageService"),
    ("setTutorialPopupClosed", "StartPageService"),
    ("shouldShowMacOSDeprecationWarning", "StartPageService"),
    ("shouldShowWinOSDeprecationWarning", "StartPageService"),
    ("startTutorial", "StartPageService"),
    ("ClearDefaults", "StarterPlayer"),
    ("ExecuteActionButton", "StartupMessageService"),
    ("GetStartupMessage", "StartupMessageService"),
    ("GetPaginatedMemoryByTexture", "Stats"),
    ("FinishTask", "StopWatchReporter"),
    ("SendReport", "StopWatchReporter"),
    ("StartTask", "StopWatchReporter"),
    ("GetAvailableThemes", "Studio"),
    ("AutoSetupAvatarAsync", "StudioAssetService"),
    ("AutoSetupSerializedAvatarAsync", "StudioAssetService"),
    ("CancelAutoSetupAvatarAsync", "StudioAssetService"),
    ("ConvertToPackageUpload", "StudioAssetService"),
    ("DEPRECATED_SerializeInstances", "StudioAssetService"),
    ("FireOnUGCSubmitCompleted", "StudioAssetService"),
    ("PromptSaveInstanceToRobloxAsync", "StudioAssetService"),
    ("PublishPackage", "StudioAssetService"),
    ("RequestAvatarAutosetupAsync", "StudioAssetService"),
    ("ResolveSaveInstanceToRoblox", "StudioAssetService"),
    ("SerializeInstances", "StudioAssetService"),
    ("ShowSaveToRoblox", "StudioAssetService"),
    ("UpdatePublishedPackage", "StudioAssetService"),
    ("InFocusMode", "StudioCameraService"),
    ("InterpolateView", "StudioCameraService"),
    ("SetFocusLock", "StudioCameraService"),
    ("CanCaptureScreenshot", "StudioCaptureService"),
    ("CapturePluginGui", "StudioCaptureService"),
    ("CaptureScreenshot", "StudioCaptureService"),
    ("RequestScreenshotPermissionAsync", "StudioCaptureService"),
    ("EmulatePCDeviceWithResolution", "StudioDeviceEmulatorService"),
    ("GetCurrentDeviceId", "StudioDeviceEmulatorService"),
    ("GetCurrentOrientation", "StudioDeviceEmulatorService"),
    ("HasDeviceWithId", "StudioDeviceEmulatorService"),
    ("SetCurrentDeviceId", "StudioDeviceEmulatorService"),
    ("SetCurrentOrientation", "StudioDeviceEmulatorService"),
    ("CreateDeviceAsync", "StudioDeviceSimulatorService"),
    ("GetDeviceAsync", "StudioDeviceSimulatorService"),
    ("GetDeviceInfoAsync", "StudioDeviceSimulatorService"),
    ("GetDeviceListAsync", "StudioDeviceSimulatorService"),
    ("GetOrientationAsync", "StudioDeviceSimulatorService"),
    ("GetPixelDensityAsync", "StudioDeviceSimulatorService"),
    ("GetRegisteredSimulators", "StudioDeviceSimulatorService"),
    ("GetResolutionAsync", "StudioDeviceSimulatorService"),
    ("GetScalingModeAsync", "StudioDeviceSimulatorService"),
    ("RegisterSimulator", "StudioDeviceSimulatorService"),
    ("RemoveDeviceAsync", "StudioDeviceSimulatorService"),
    ("SetDeviceAsync", "StudioDeviceSimulatorService"),
    ("SetOrientationAsync", "StudioDeviceSimulatorService"),
    ("SetPixelDensityAsync", "StudioDeviceSimulatorService"),
    ("SetResolutionAsync", "StudioDeviceSimulatorService"),
    ("SetScalingModeAsync", "StudioDeviceSimulatorService"),
    ("StopSimulationAsync", "StudioDeviceSimulatorService"),
    ("UnregisterSimulator", "StudioDeviceSimulatorService"),
    ("UpdateDeviceAsync", "StudioDeviceSimulatorService"),
    ("ClearUploadNames", "StudioPublishService"),
    ("CloseAfterPublish", "StudioPublishService"),
    ("PublishAs", "StudioPublishService"),
    ("PublishThenTurnOnTeamCreate", "StudioPublishService"),
    ("RefreshDocumentDisplayName", "StudioPublishService"),
    ("RegisterPublishHold", "StudioPublishService"),
    ("SaveOrPublishPlaceToRobloxIsCanceled", "StudioPublishService"),
    ("SetTeamCreateOnPublishInfo", "StudioPublishService"),
    ("SetUniverseDisplayName", "StudioPublishService"),
    ("SetUploadNames", "StudioPublishService"),
    ("ShowSaveOrPublishPlaceToRoblox", "StudioPublishService"),
    ("GetSdk", "StudioSdkService"),
    ("SetSdk", "StudioSdkService"),
    ("AnimationIdSelected", "StudioService"),
    ("CopyToClipboard", "StudioService"),
    ("GetBadgeConfigureUrl", "StudioService"),
    ("GetBadgeUploadUrl", "StudioService"),
    ("GetResourceByCategory", "StudioService"),
    ("GetStartupAssetId", "StudioService"),
    ("GetStartupPluginId", "StudioService"),
    ("GetTermsOfUseUrl", "StudioService"),
    ("GizmoRaycast", "StudioService"),
    ("HasInternalPermission", "StudioService"),
    ("IsPluginInstalled", "StudioService"),
    ("IsPluginUpToDate", "StudioService"),
    ("OpenInBrowser_DONOTUSE", "StudioService"),
    ("PromptImportFile", "StudioService"),
    ("PromptImportFileAsync", "StudioService"),
    ("PromptImportFiles", "StudioService"),
    ("PromptImportFilesAsync", "StudioService"),
    ("SetPluginEnabled", "StudioService"),
    ("ShowPublishToRoblox", "StudioService"),
    ("TryInstallPlugin", "StudioService"),
    ("UninstallPlugin", "StudioService"),
    ("UpdatePluginManagement", "StudioService"),
    ("ApplyFillInBox", "StudioWidgetsService"),
    ("ApplyHighlight", "StudioWidgetsService"),
    ("ApplyShadows", "StudioWidgetsService"),
    ("ApplySpotlight", "StudioWidgetsService"),
    ("GetWidgetFromLabel", "StudioWidgetsService"),
    ("GetWidgetFromPluginGui", "StudioWidgetsService"),
    ("HideSpotlight", "StudioWidgetsService"),
    ("CloseGameIfUserDoesntHavePerms", "TeamCreateService"),
    ("Block", "TeleportService"),
    ("GetThirdPartyTeleportInfo", "TeleportService"),
    ("PromptExperienceDetailsCompleted", "TeleportService"),
    ("TeleportCancel", "TeleportService"),
    ("TeleportReconnect", "TeleportService"),
    ("TeleportTrustedBackForth", "TeleportService"),
    ("TeleportTrustedBackHistory", "TeleportService"),
    ("TeleportedPlacesBackHistory", "TeleportService"),
    ("TeleportedUniversesBackHistory", "TeleportService"),
    ("UnblockAsync", "TeleportService"),
    ("SendDictatedSpeechUniverseChatAsync", "TextChatService"),
    ("SendUniverseChatMessageAsync", "TextChatService"),
    ("SendUniverseChatPresetAsync", "TextChatService"),
    ("GetFamilyInfoAsync", "TextService"),
    ("GetFontMemoryData", "TextService"),
    ("SetResolutionScale", "TextService"),
    ("CancelGenerationRequest", "TextureGenerationService"),
    ("CreatePartGroup", "TextureGenerationService"),
    ("GenerateTexture", "TextureGenerationService"),
    ("GetQuotasAsync", "TextureGenerationService"),
    ("PreviewTexture", "TextureGenerationService"),
    ("FinishSpan", "TracerService"),
    ("StartSpan", "TracerService"),
    ("GetMainViewSessionId", "TutorialService"),
    ("HasUserCompletedTutorial", "TutorialService"),
    ("HideWidgets", "TutorialService"),
    ("PromptClosePlace", "TutorialService"),
    ("SetTutorialCompletionStatus", "TutorialService"),
    ("ShouldLaunchTutorial", "TutorialService"),
    ("ShowWidgets", "TutorialService"),
    ("AreInstanceTreesEquivalent", "UGCValidationService"),
    ("CalculateAverageEditableCageMeshDistance", "UGCValidationService"),
    ("CalculateBodyMaxCageDistance", "UGCValidationService"),
    ("CalculateEditableMeshInsideMeshPercentage", "UGCValidationService"),
    ("CalculateEditableMeshModifiedCageBoundingBox", "UGCValidationService"),
    ("CalculateEditableMeshNumModifiedCageUVsInSet", "UGCValidationService"),
    ("CalculateEditableMeshTotalSurfaceArea", "UGCValidationService"),
    ("CalculateEditableMeshUniqueUVCount", "UGCValidationService"),
    ("CanLoadAsset", "UGCValidationService"),
    ("CheckEditableMeshInCameraFrustum", "UGCValidationService"),
    ("CreateEditableImageFromBinaryStringRobloxOnly", "UGCValidationService"),
    ("CreateEditableImageOriginalSizeAsync", "UGCValidationService"),
    ("CreateEditableMeshFromBinaryStringRobloxOnly", "UGCValidationService"),
    ("DoesMeshHaveSkinningData", "UGCValidationService"),
    ("DoesSurfaceAppearanceMatchTexturePackAsync", "UGCValidationService"),
    ("FetchAssetWithFormat", "UGCValidationService"),
    ("GetBoundingBoxManipulationData", "UGCValidationService"),
    ("GetDynamicHeadEditableMeshInactiveControls", "UGCValidationService"),
    ("GetEditableCagingRelevancyMetrics", "UGCValidationService"),
    ("GetEditableImageSize", "UGCValidationService"),
    ("GetEditableMeshMaxNearbyVerticesCollisions", "UGCValidationService"),
    ("GetEditableMeshSkinningTransferJointsInfo", "UGCValidationService"),
    ("GetEditableMeshTriCount", "UGCValidationService"),
    ("GetEditableMeshVertColors", "UGCValidationService"),
    ("GetEditableMeshVerticesSimilarityRate", "UGCValidationService"),
    ("GetEditableMeshVerts", "UGCValidationService"),
    ("GetExpectedTposeRotation", "UGCValidationService"),
    ("GetFacsDrivenJointNamesFromEditableMesh", "UGCValidationService"),
    ("GetLayeredClothingPostDeformationSize", "UGCValidationService"),
    ("GetMaximalJointDistancesWithinFacs", "UGCValidationService"),
    ("GetMeshDataBinaryString", "UGCValidationService"),
    ("GetMeshVerts", "UGCValidationService"),
    ("GetMinAndMaxMeshSizeAcrossAllFacs", "UGCValidationService"),
    ("GetPropertyValue", "UGCValidationService"),
    ("GetSkinnedJointNamesFromEditableMesh", "UGCValidationService"),
    ("IsDeformedLayeredClothingOutOfRenderBounds", "UGCValidationService"),
    ("IsEditableMeshNumCoplanarIntersectionsOverLimit", "UGCValidationService"),
    ("RegisterAlternateMesh", "UGCValidationService"),
    ("RegisterUGCValidationFunction", "UGCValidationService"),
    ("ReportUGCValidationCounter", "UGCValidationService"),
    ("ReportUGCValidationFailureTelemetry", "UGCValidationService"),
    ("ReportUGCValidationTelemetry", "UGCValidationService"),
    ("ResetCollisionFidelity", "UGCValidationService"),
    ("ResetCollisionFidelityWithEditableMeshDataLua", "UGCValidationService"),
    ("SetMeshIdBlocking", "UGCValidationService"),
    ("ValidateDynamicHeadEditableMesh", "UGCValidationService"),
    ("ValidateEditableMeshCageMeshIntersection", "UGCValidationService"),
    ("ValidateEditableMeshCageUVCoincident", "UGCValidationService"),
    ("ValidateEditableMeshCageUVTriangleArea", "UGCValidationService"),
    ("ValidateEditableMeshFacialBounds", "UGCValidationService"),
    ("ValidateEditableMeshFacialExpressiveness", "UGCValidationService"),
    ("ValidateEditableMeshMisMatchUV", "UGCValidationService"),
    ("ValidateEditableMeshOverlappingVertices", "UGCValidationService"),
    ("ValidateEditableMeshTriangleArea", "UGCValidationService"),
    ("ValidateEditableMeshUVDuplicates", "UGCValidationService"),
    ("ValidateEditableMeshUVSpace", "UGCValidationService"),
    ("ValidateEditableMeshUVValuesInReference", "UGCValidationService"),
    ("ValidateEditableMeshUniqueUVCount", "UGCValidationService"),
    ("ValidateEditableMeshVertColors", "UGCValidationService"),
    ("ValidateHSRMeshIds", "UGCValidationService"),
    ("ValidateLeaderSkinnedVertsNearCageIslands", "UGCValidationService"),
    ("ValidatePartBBoxAfterFullFacs", "UGCValidationService"),
    ("ValidatePropertiesSensible", "UGCValidationService"),
    ("ValidateSkinnedEditableMesh", "UGCValidationService"),
    ("GetInstanceByRfc4122String", "UniqueIdLookupService"),
    ("GetOrCreateUniqueId", "UniqueIdLookupService"),
    ("AppendTempAssetId", "UnvalidatedAssetService"),
    ("AppendVantagePoint", "UnvalidatedAssetService"),
    ("UpgradeTempAssetId", "UnvalidatedAssetService"),
    ("GetDeviceLevel", "UserInputService"),
    ("GetDeviceType", "UserInputService"),
    ("GetPasteText", "UserInputService"),
    ("SendAppUISizes", "UserInputService"),
    ("GameStreamingEnabled", "VideoService"),
    ("CreateClient", "WebSocketService"),
    ("Send", "WebSocketClient"),
    ("Close", "WebSocketClient"),
    ("CloseWindow", "WebViewService"),
    ("IsAvailable", "WebViewService"),
    ("MutateWindow", "WebViewService"),
    ("OpenWindow", "WebViewService"),
    ("OpenWindowV2", "WebViewService"),
    ("BeginDrag", "WindowProtocolService"),
    ("Close", "WindowProtocolService"),
    ("EndDrag", "WindowProtocolService"),
    ("GetLogicalCaptionButtonsBounds", "WindowProtocolService"),
    ("GetNativeTitleBarControlsPosition", "WindowProtocolService"),
    ("GetTitleBarMode", "WindowProtocolService"),
    ("GetWindowState", "WindowProtocolService"),
    ("IsAvailable", "WindowProtocolService"),
    ("Maximize", "WindowProtocolService"),
    ("Minimize", "WindowProtocolService"),
    ("OnDragAreaDoubleClicked", "WindowProtocolService"),
    ("OnDragAreaRightClicked", "WindowProtocolService"),
    ("Restore", "WindowProtocolService"),
    ("SetCustomTitleBarHeight", "WindowProtocolService"),
    ("SetTitleBarMode", "WindowProtocolService"),
    ("ShouldRenderTitleBarControlsNatively", "WindowProtocolService"),
    ("ApplyRecommendedStreamingSettings", "Workspace"),
    ("CalculateJumpDistance", "Workspace"),
    ("CalculateJumpHeight", "Workspace"),
    ("CalculateJumpPower", "Workspace"),
    ("ExperimentalSolverIsEnabled", "Workspace"),
    ("SetAvatarUnificationMode", "Workspace"),
    ("SetMeshPartHeadsAndAccessories", "Workspace"),
    ("SetPhysicsThrottleEnabled", "Workspace"),
    ("ZoomToExtents", "Workspace"),
    ("GetDebugId", "Instance"),];

/// Written in Luau (services.luau) because they yield or throw a table.
pub const LUA_METHODS: &[(&str, &str)] = &[
    ("Error", "LogService"),
    ("Error", "Logger"),
    ("GetLogHistoryAsync", "LogService"),
    ("SavePlace", "DataModel"),
    ("RequestLimitedAsync", "HttpRbxApiService"),
    ("GetAsync", "HttpRbxApiService"),
    ("GetAsyncFullUrl", "HttpRbxApiService"),
    ("PostAsync", "HttpRbxApiService"),
    ("PostAsyncFullUrl", "HttpRbxApiService"),
    ("RequestAsync", "HttpRbxApiService"),
    ("GetPlayerSegmentsAsync", "AnalyticsService"),
    ("CachePartOperationsAsync", "AssetService"),
    ("CanEditAssetAsync", "AssetService"),
    ("CreateEditableImageFromDownloadAsync", "AssetService"),
    ("CreatePlaceAsync", "AssetService"),
    ("SavePlaceAsync", "AssetService"),
    ("GenerateMeshAsync", "GenerationService"),
    ("GenerateModelAsync", "GenerationService"),
    ("InternalGenerateMeshAsync", "GenerationService"),
    ("LoadModelFromUrlAsync", "GenerationService"),
    ("ExportInstanceToGlbAsync", "GenerationService"),
    ("PromptRobuxTransferAsync", "MarketplaceService"),
    ("SerializeInstancesAsync", "SerializationService"),
    ("DeserializeInstancesAsync", "SerializationService"),
    ("GetAsync", "HttpService"),
    ("PostAsync", "HttpService"),
    ("RequestAsync", "HttpService"),
    ("ClientRequestDataAsync", "HeapProfilerService"),
    ("ServerRequestDataAsync", "HeapProfilerService"),
    ("DumpToFileAsync", "MicroProfilerService"),
    ("HttpRequestAsync", "OpenCloudService"),
    ("CreateAssetAndWaitForAssetId", "PublishService"),
    ("CreateAssetOrAssetVersionAndPollAssetWithTelemetryAsync", "PublishService"),
    ("CreateAssetOrAssetVersionAndPollAssetWithTelemetryAsyncWithAddParam", "PublishService"),
    ("CreateAssetOrAssetVersionAndPollAssetWithTelemetryAsyncWithAddParamErrorJson", "PublishService"),
    ("PublishCageMeshAsync", "PublishService"),
    ("PublishDescendantAssetsAsync", "PublishService"),
    ("ExecuteMultiplayerTestAsync", "StudioTestService"),
    ("ExecutePlayModeAsync", "StudioTestService"),
    ("ExecuteRunModeAsync", "StudioTestService"),
    ("UploadAssetFromContentAsync", "AssetImportService"),
    ("UploadAssetFromPathAsync", "AssetImportService"),
    ("UploadVersionedAssetFromContentAsync", "AssetImportService"),
    ("UploadVersionedAssetFromPathAsync", "AssetImportService"),
    ("GetLayeredClothingPostDeformationSizeAsync", "UGCValidationService"),
    ("GetSerializedSizeExcludingCollisionAsync", "UGCValidationService"),
    ("FetchAssetQualitySummaryFromJobIdV2Async", "AssetQualityService"),
    ("FetchAssetQualitySummaryFromUrlAsync", "AssetQualityService"),
    ("CompressImageAsync", "LoadedFileService"),
];

pub const EVENTS: &[(&str, &str)] = &[
    // Fired from the session's output (services `on_leave`), deferred as in Studio.
    ("MessageOut", "LogService"),
    ("HttpResultOut", "LogService"),
    ("OnHttpResultApproved", "LogService"),
    ("ServerMessageOut", "LogService"),
    ("ServerHttpResultOut", "LogService"),
    ("ServerContextOut", "LogService"),
    ("StatsReceived", "ClientReplicator"),
    // Fired at once by the logger's own calls, on it and the loggers above it.
    ("MessageOut", "Logger"),
    // LocalStorageService:SetItem (services_core.luau).
    ("ItemWasSet", "LocalStorageService"),
    // ScriptProfilerService:ClientRequestData / ServerRequestData (services_core.luau).
    ("OnNewData", "ScriptProfilerService"),
    // StarterGui:SetCoreGuiEnabled (runtime_ext.rs).
    ("CoreGuiChangedSignal", "StarterGui"),
    // Connectable for CoreScripts even without a native theme provider; it
    // does not fire until such a provider is implemented.
    ("OnLuaThemeUpdated", "SystemThemeService"),
    // ChangeHistoryService notifications (fired by chs_pump).
    ("OnUndo", "ChangeHistoryService"),
    ("OnRedo", "ChangeHistoryService"),
    ("OnRecordingStarted", "ChangeHistoryService"),
    ("OnRecordingFinished", "ChangeHistoryService"),
    // VirtualInputManager completed operations (never fired: no recorder).
    ("PlaybackCompleted", "VirtualInputManager"),
    ("RecordingCompleted", "VirtualInputManager"),
    ("AllNotificationsReadFromRibbon", "RibbonNotificationService"),
    ("NewNotificationFromRibbon", "RibbonNotificationService"),
    ("NotificationReadFromRibbon", "RibbonNotificationService"),
    ("ToggleNotificationTray", "RibbonNotificationService"),
    ("ConnectionAccepted", "NetworkClient"),
    ("ConnectionFailed", "NetworkClient"),
    ("StoreWasCleared", "LocalStorageService"),
    ("ActiveScriptDocumentChanged", "ScriptEditorService"),
    ("TextDocumentDidChange", "ScriptEditorService"),
    ("TextDocumentDidClose", "ScriptEditorService"),
    ("TextDocumentDidOpen", "ScriptEditorService"),
    ("SelectionChanged", "ScriptDocument"),
    ("ViewportChanged", "ScriptDocument"),
    ("SelectionChanged", "Selection"),
    ("SelectionChangedThisFrame", "Selection"),
    ("OnUserLayerLoadingStatusChanged", "IXPService"),
    ("OnBrowserTrackerLayerLoadingStatusChanged", "IXPService"),
    ("OnCreatorLayerLoadingStatusChanged", "IXPService"),
    ("SessionChanged", "SessionService"),
    ("OnContextRegistered", "AudioFocusService"),
    ("OnContextUnregistered", "AudioFocusService"),
    ("OnDeafenVoiceAudio", "AudioFocusService"),
    ("OnUndeafenVoiceAudio", "AudioFocusService"),
    ("DeviceListChanged", "SoundService"),
    ("AudioDeviceInputAdded", "SoundService"),
    ("AudioInstanceAdded", "SoundService"),
    ("MaterialFillToolEnabledChanged", "MaterialService"),
    ("OverrideStatusChanged", "MaterialService"),
    ("OnCrossExperienceStarted", "ExperienceService"),
    ("OnCrossExperienceStopped", "ExperienceService"),
    ("OnNewJoinAttempt", "ExperienceService"),
    ("PlaceJoinStateChanged", "ExperienceService"),
    ("QueuePositionChanged", "ExperienceService"),
    ("ScreenshotContentReady", "SafetyService"),
    ("ScreenshotUploaded", "SafetyService"),
    ("PerformanceStatsVisibleChanged", "UserGameSettings"),
    ("ActiveUserSignedOut", "ThirdPartyUserService"),
    ("RccConnectionChanged", "NotificationService"),
    ("RccEventReceived", "NotificationService"),
    ("Roblox17sConnectionChanged", "NotificationService"),
    ("Roblox17sEventReceived", "NotificationService"),
    ("RobloxConnectionChanged", "NotificationService"),
    ("RobloxEventReceived", "NotificationService"),
    ("TopicNotificationReceived", "NotificationService"),
    ("TopicSubscriptionError", "NotificationService"),
    ("TopicTokenExpiry", "NotificationService"),
    ("AdTeleportEnded", "AdService"),
    ("AdTeleportInitiated", "AdService"),
    ("RewardedVideoAdEnded", "AdService"),
    ("RewardedVideoAdStarted", "AdService"),
    ("ShowDynamicEudsaDisclosure", "AdService"),
    ("ShowReportAdPopup", "AdService"),
    ("adGuiRegisterUI", "AdService"),
    ("AnimationPlayedCoreScript", "Animator"),
    ("AnimationStreamTrackPlayed", "Animator"),
    ("BadgeAwarded", "BadgeService"),
    ("OnBadgeAwarded", "BadgeService"),
    ("CaptureObjectSavedInternal", "CaptureService"),
    ("CaptureSavedInternal", "CaptureService"),
    ("OpenCapturePermissionsPrompt", "CaptureService"),
    ("OpenSaveCapturesPrompt", "CaptureService"),
    ("OpenShareCapturePrompt", "CaptureService"),
    ("UserVideoCaptureFailed", "CaptureService"),
    ("UserVideoCaptureStartFailed", "CaptureService"),
    ("VideoCaptureInProgress", "CaptureService"),
    ("ScreenshotReady", "DataModel"),
    ("ScreenshotSavedToAlbum", "DataModel"),
    ("OpenAllowInventoryReadAccess", "AvatarEditorService"),
    ("OpenPromptCreateOufit", "AvatarEditorService"),
    ("OpenPromptDeleteOutfit", "AvatarEditorService"),
    ("OpenPromptRenameOutfit", "AvatarEditorService"),
    ("OpenPromptSaveAvatar", "AvatarEditorService"),
    ("OpenPromptSetFavorite", "AvatarEditorService"),
    ("OpenPromptUpdateOutfit", "AvatarEditorService"),
    ("PromptApplyProfileConfigurationCompleted", "AvatarEditorService"),
    ("PromptSaveAvatarThumbnailCustomizationCompleted", "AvatarEditorService"),
    ("ChallengeAbandonedEvent", "GenericChallengeService"),
    ("ChallengeCompletedEvent", "GenericChallengeService"),
    ("ChallengeInvalidatedEvent", "GenericChallengeService"),
    ("ChallengeLoadedEvent", "GenericChallengeService"),
    ("ChallengeRequiredEvent", "GenericChallengeService"),
    ("DevicesChanged", "VideoCaptureService"),
    ("Error", "VideoCaptureService"),
    ("Started", "VideoCaptureService"),
    ("Stopped", "VideoCaptureService"),
    ("VideoRecordingChangeRequest", "GameSettings"),
    ("UserGuiRenderingChanged", "CoreGui"),
    ("OpenShareSheetWithLink", "SocialService"),
    ("PlayerPartyDataChanged", "SocialService"),
    ("PromptInviteRequested", "SocialService"),
    ("PromptIrisInviteRequested", "SocialService"),
    ("SelfViewHidden", "SocialService"),
    ("SelfViewVisible", "SocialService"),
    ("ShowPromptFeedbackSubmission", "SocialService"),
    ("ShowPromptFeedbackUnavailable", "SocialService"),
    ("ShowPromptRsvpToEvent", "SocialService"),
    ("ShowJoinPrompt", "GroupService"),
    ("OpenSelfieConsent", "AvatarCreationService"),
    ("OpenSelfieQRCode", "AvatarCreationService"),
    ("UgcValidationFailure", "AvatarCreationService"),
    ("UgcValidationSuccess", "AvatarCreationService"),
    ("ClientLuaDialogRequested", "MarketplaceService"),
    ("ClientPurchaseSuccess", "MarketplaceService"),
    ("GamePassFreeTrialRedeemed", "MarketplaceService"),
    ("NativePurchaseFinished", "MarketplaceService"),
    ("NativePurchaseFinishedV2", "MarketplaceService"),
    ("NativePurchaseFinishedWithLocalPlayer", "MarketplaceService"),
    ("NativePurchaseFinishedWithLocalPlayerV2", "MarketplaceService"),
    ("OpenShopRequested", "MarketplaceService"),
    ("PrepareCollectiblesPurchaseRequested", "MarketplaceService"),
    ("PromptBulkPurchaseRefreshed", "MarketplaceService"),
    ("PromptBulkPurchaseRequested", "MarketplaceService"),
    ("PromptBulkPurchaseRequestedV2", "MarketplaceService"),
    ("PromptBulkPurchaseRequestedV3", "MarketplaceService"),
    ("PromptBundlePurchaseRequested", "MarketplaceService"),
    ("PromptCancelSubscriptionRequested", "MarketplaceService"),
    ("PromptCollectibleBundlePurchaseRequested", "MarketplaceService"),
    ("PromptCollectiblesPurchaseRequested", "MarketplaceService"),
    ("PromptGamePassPurchaseRequested", "MarketplaceService"),
    ("PromptPremiumPurchaseRequested", "MarketplaceService"),
    ("PromptProductPurchaseRequested", "MarketplaceService"),
    ("PromptPurchaseRequested", "MarketplaceService"),
    ("PromptPurchaseRequestedV2", "MarketplaceService"),
    ("PromptRobloxPurchaseRequested", "MarketplaceService"),
    ("PromptRobloxSubscriptionPurchaseRequested", "MarketplaceService"),
    ("PromptRobuxTransferRequested", "MarketplaceService"),
    ("PromptRobuxTransferSubscriptionUpsellRequested", "MarketplaceService"),
    ("PromptSubscriptionPurchaseRequested", "MarketplaceService"),
    ("PromptVIPServerPurchaseRequested", "MarketplaceService"),
    ("RefreshBulkPurchaseRequested", "MarketplaceService"),
    ("RobuxTransferCompleted", "MarketplaceService"),
    ("ServerPurchaseVerification", "MarketplaceService"),
    ("ThirdPartyPurchaseFinished", "MarketplaceService"),
    ("UserSubscriptionStatusChanged", "MarketplaceService"),
    ("ComputerCameraMovementModeRegistered", "PlayerScripts"),
    ("ComputerMovementModeRegistered", "PlayerScripts"),
    ("TouchCameraMovementModeRegistered", "PlayerScripts"),
    ("TouchMovementModeRegistered", "PlayerScripts"),
    // Source links and SetValue (services `newindex`, services.luau).
    ("ReceiverConnected", "CustomEvent"),
    ("ReceiverDisconnected", "CustomEvent"),
    ("EventConnected", "CustomEventReceiver"),
    ("EventDisconnected", "CustomEventReceiver"),
    ("SourceValueChanged", "CustomEventReceiver"),
    // A tag coming into use (services `step`). TagRemoved exists but Studio
    // didn't fire it when the last instance lost the tag (Run test), and
    // neither does this.
    ("TagAdded", "CollectionService"),
    ("TagRemoved", "CollectionService"),
    // GetService making a service / a service leaving (services `step`).
    ("ServiceAdded", "ServiceProvider"),
    ("ServiceRemoving", "ServiceProvider"),
    // Every property change of an instance in the DataModel (`item_changed`).
    ("ItemChanged", "DataModel"),
    // HttpService:CreateWebStreamClient's client, from its connection's
    // thread (services `step` drains them once a frame).
    ("Opened", "WebStreamClient"),
    ("MessageReceived", "WebStreamClient"),
    ("Error", "WebStreamClient"),
    ("Closed", "WebStreamClient"),
    // Never fired in a Play test, in Studio or here: there is nothing to
    // drive them (no fullscreen switch or Studio-mode change in a test
    // session, no live server lifecycle, restarts or memory warnings, the
    // legacy gear-type settings never change, no MicroProfiler capture).
    ("FullscreenChanged", "UserGameSettings"),
    ("StudioModeChanged", "UserGameSettings"),
    ("ServerLifecycleChanged", "DataModel"),
    ("ServerRestartScheduled", "DataModel"),
    ("ServerLowMemoryWarning", "DataModel"),
    ("AllowedGearTypeChanged", "DataModel"),
    ("DataChanged", "MicroProfilerService"),
    // Prediction: nothing is resimulated in rustudio (or in a Studio test),
    // so neither fires. Game scripts may index both, connect to Rollback,
    // but not to Misprediction (PluginOrOpenCloud: crates/rustudio-engine/src/security.rs).
    ("Misprediction", "RunService"),
    ("Rollback", "RunService"),
    ("MagicLoginEvent", "AccountService"),
    ("Suspended", "PlatformService"),
    ("WriteActivityHistoryEventFromStudio", "ActivityHistoryEventService"),
    ("CampaignEligibilityResponseFailureSignalFromClient", "AdService"),
    ("CampaignEligibilityResponseSuccessSignalFromClient", "AdService"),
    ("GetCampaignEligibilitySignalFromServer", "AdService"),
    ("ReportImpressionSignal", "AdService"),
    ("ReportTeleportSignal", "AdService"),
    ("ServeAdResponseSignal", "AdService"),
    ("ServeAdSignal", "AdService"),
    ("rewardedVideoAdPlayServerToClient", "AdService"),
    ("rewardedVideoAdPlayServerToClientWithPlacement", "AdService"),
    ("rewardedVideoAdResultClientToServer", "AdService"),
    ("AnnotationAdded", "AnnotationsService"),
    ("AnnotationDeleted", "AnnotationsService"),
    ("AnnotationEdited", "AnnotationsService"),
    ("AnnotationResolved", "AnnotationsService"),
    ("ServerLoadAnnotationReplies", "AnnotationsService"),
    ("ServerLoadAnnotations", "AnnotationsService"),
    ("ServerLoadResolvedAnnotations", "AnnotationsService"),
    ("OnBecomeActive", "AppLifecycleObserverService"),
    ("OnDetach", "AppLifecycleObserverService"),
    ("OnHide", "AppLifecycleObserverService"),
    ("OnResignActive", "AppLifecycleObserverService"),
    ("OnStart", "AppLifecycleObserverService"),
    ("OnUnhide", "AppLifecycleObserverService"),
    ("OnGameLeft", "AppRatingPromptService"),
    ("SingleFileChanged", "AssetImportService"),
    ("StartSingleMeshImport", "AssetImportService"),
    ("AssetImportedSignal", "AssetManagerService"),
    ("ImportSessionFinished", "AssetManagerService"),
    ("ImportSessionStarted", "AssetManagerService"),
    ("AudioMetadataFailedResponse", "AssetService"),
    ("AudioMetadataRequest", "AssetService"),
    ("AudioMetadataResponse", "AssetService"),
    ("OpenCreateResultModal", "AssetService"),
    ("OpenPublishResultModal", "AssetService"),
    ("FixedRateTick", "AuroraService"),
    ("Step", "AuroraService"),
    ("OnClientFeatures", "AvatarChatService"),
    ("RefreshClientFeatures", "AvatarChatService"),
    ("AvatarAssetModerationCompleted", "AvatarCreationService"),
    ("AvatarModerationCompleted", "AvatarCreationService"),
    ("AvatarOutfitModerationCompleted", "AvatarCreationService"),
    ("ReplicateAvatarGenerationImageIdWithErrorType", "AvatarCreationService"),
    ("ReplicateAvatarModel", "AvatarCreationService"),
    ("ReplicateAvatarPreviewUrl", "AvatarCreationService"),
    ("RequestAvatarGenerationImage", "AvatarCreationService"),
    ("RequestAvatarModel", "AvatarCreationService"),
    ("RequestAvatarPreviewUrl", "AvatarCreationService"),
    ("NotifyBustAvatarFetchCache", "AvatarEditorService"),
    ("DiscardRequested", "AvatarSettings"),
    ("RefreshPluginState", "AvatarSettings"),
    ("AuthCookieCopiedToEngine", "BrowserService"),
    ("BrowserWindowClosed", "BrowserService"),
    ("BrowserWindowWillNavigate", "BrowserService"),
    ("JavaScriptCallback", "BrowserService"),
    ("BugReportRequested", "BugReporterService"),
    ("AssetImported", "BulkImportService"),
    ("BulkImportFinished", "BulkImportService"),
    ("BulkImportStarted", "BulkImportService"),
    ("CaptureBegan", "CaptureService"),
    ("CaptureEnded", "CaptureService"),
    ("CaptureSaved", "CaptureService"),
    ("OnCaptureAndMetadataSignatureResult", "CaptureService"),
    ("RequestCaptureAndMetadataSignature", "CaptureService"),
    ("UserCaptureSaved", "CaptureService"),
    ("SendCreateInstanceFromStudio", "ChangeHistoryStreamingService"),
    ("SendDeleteInstanceFromStudio", "ChangeHistoryStreamingService"),
    ("SendReparentInstanceFromStudio", "ChangeHistoryStreamingService"),
    ("SendTerrainChangeFromStudio", "ChangeHistoryStreamingService"),
    ("ClientToServerFilterMessageSignalV2", "Chat"),
    ("ClientToServerReportUnfilteredSignal", "Chat"),
    ("ModerationModeEnabledChanged", "Chat"),
    ("ReconcileCommunicationAccessSignal", "Chat"),
    ("ServerToClientUnderOver13FilteredResponseSignal", "Chat"),
    ("CollaboratorIdleUpdate", "CollaboratorsService"),
    ("CollaboratorInstanceCreatedSignal", "CollaboratorsService"),
    ("CollaboratorInstanceDestroyedSignal", "CollaboratorsService"),
    ("CollaboratorStatusUpdateRequestedSignal", "CollaboratorsService"),
    ("CollaboratorStatusUpdatedSignal", "CollaboratorsService"),
    ("MultiGetCanCollaborateRetrieved", "CollaboratorsService"),
    ("ServerMultiGetCanCollaborateRequested", "CollaboratorsService"),
    ("ToggleSelectionHighlightsSignal", "CollaboratorsService"),
    ("ItemAdded", "CollectionService"),
    ("ItemRemoved", "CollectionService"),
    ("BenefitStatusReceived", "CommerceService"),
    ("FetchReceipt", "CommerceService"),
    ("InExperienceBrowserRequested", "CommerceService"),
    ("PromptCommerceProductPurchaseFinished", "CommerceService"),
    ("PromptCommerceProductPurchaseRequested", "CommerceService"),
    ("PurchaseBrowserClosed", "CommerceService"),
    ("InputContextsChanged", "ContextActionService"),
    ("GuidLineContentsChanged", "CrossDMScriptChangeListener"),
    ("GuidNameChanged", "CrossDMScriptChangeListener"),
    ("ConnectionEnded", "DebuggerConnectionManager"),
    ("ConnectionStarted", "DebuggerConnectionManager"),
    ("FocusChanged", "DebuggerConnectionManager"),
    ("ExpressionAdded", "DebuggerUIService"),
    ("ExpressionsCleared", "DebuggerUIService"),
    ("PrefetchDownloadStatusChanged", "DeferredAssetManagerService"),
    ("CommitStatusChanged", "DraftsService"),
    ("DraftAdded", "DraftsService"),
    ("DraftRemoved", "DraftsService"),
    ("DraftStatusChanged", "DraftsService"),
    ("EditorsListChanged", "DraftsService"),
    ("UpdateStatusChanged", "DraftsService"),
    ("OnPolo", "ExampleV2Service"),
    ("OpenAuthPrompt", "ExperienceAuthService"),
    ("ScopeCheckResult", "ExperienceAuthService"),
    ("ItemSelectedInCaptureMode", "ExperienceStateCaptureService"),
    ("PlaybackStatusUpdated", "ExperienceStateRecordingService"),
    ("TrackerError", "FaceAnimatorService"),
    ("TrackerPrompt", "FaceAnimatorService"),
    ("FeatureTimeoutAttempt", "FeatureRestrictionManager"),
    ("FeatureTimeoutRestored", "FeatureRestrictionManager"),
    ("RefreshFeatureRestrictions", "FeatureRestrictionManager"),
    ("ShowFeatureInterventionDetails", "FeatureRestrictionManager"),
    ("ShowFeatureInterventionDetailsV2", "FeatureRestrictionManager"),
    ("TimeoutChatAttempt", "FeatureRestrictionManager"),
    ("UpdateClientFeatureTimeout", "FeatureRestrictionManager"),
    ("BroadcastPlayerSyncState", "FileSyncReplicationService"),
    ("UpdateSyncInstances", "FileSyncReplicationService"),
    ("FriendsUpdated", "FriendService"),
    ("RemoteFriendEventSignal", "FriendService"),
    ("RemoteFriendStatusSignal", "FriendService"),
    ("ReplicateGeneration", "GenerationService"),
    ("RequestGenerationReplication", "GenerationService"),
    ("MenuClosed", "GuiService"),
    ("MenuOpened", "GuiService"),
    ("OnNewData", "HeapProfilerService"),
    ("RequestData", "HeapProfilerService"),
    ("InternalDelete", "InsertService"),
    ("StatusChanged", "InstanceFileSyncService"),
    ("SyncingCollaboratorsChanged", "InstanceFileSyncService"),
    ("LightingChanged", "Lighting"),
    ("OnLuaUrl", "LinkingService"),
    ("BeginEdit", "LiveScriptingService"),
    ("BroadcastMessage", "LiveScriptingService"),
    ("EndEdit", "LiveScriptingService"),
    ("FailedToOpen", "LiveScriptingService"),
    ("KickFromEdit", "LiveScriptingService"),
    ("LiveEditingClientConfiguration", "LiveScriptingService"),
    ("OpenedWithSource", "LiveScriptingService"),
    ("SendAtomicOperation", "LiveScriptingService"),
    ("SendAtomicUpdateResponse", "LiveScriptingService"),
    ("SendOperation", "LiveScriptingService"),
    ("SyncStatusChanged", "LiveSyncService"),
    ("DynamicTranslationServerToClientResponse", "LocalizationService"),
    ("TextScraperClientMessageWithPlayerSignal", "LocalizationService"),
    ("RequestTranscoderStatusTracking", "LodDataService"),
    ("RequestHttpResultApprovedSignal", "LogService"),
    ("RequestScriptExecutionSignal", "LogService"),
    ("RequestServerHttpResultSignal", "LogService"),
    ("RequestServerOutputSignal", "LogService"),
    ("RequestSettingsChange", "LogService"),
    ("ServerVariantMessageOut", "LogService"),
    ("LoginFailed", "LoginService"),
    ("LoginSucceeded", "LoginService"),
    ("AssetTypePurchased", "MarketplaceService"),
    ("ConfirmPlayerHasRobloxSubscription", "MarketplaceService"),
    ("ConfirmPlayerMembership", "MarketplaceService"),
    ("ConfirmUserSubscriptionPurchase", "MarketplaceService"),
    ("LuaDialogCallbackSignal", "MarketplaceService"),
    ("MockConfirmUserSubscriptionPurchase", "MarketplaceService"),
    ("MockPurchasePremium", "MarketplaceService"),
    ("MockPurchaseRobloxSubscription", "MarketplaceService"),
    ("PromptBulkPurchaseFinished", "MarketplaceService"),
    ("PromptNativePurchaseRequested", "MarketplaceService"),
    ("PromptNativePurchaseRequestedWithLocalPlayer", "MarketplaceService"),
    ("PromptNativePurchaseRequestedWithLocalPlayerWithPaymentSessionId", "MarketplaceService"),
    ("PromptNativePurchaseRequestedWithPaymentSessionId", "MarketplaceService"),
    ("PromptThirdPartyPurchaseRequested", "MarketplaceService"),
    ("MetaBreakpointAdded", "MetaBreakpointManager"),
    ("MetaBreakpointChanged", "MetaBreakpointManager"),
    ("MetaBreakpointRemoved", "MetaBreakpointManager"),
    ("MetaBreakpointSetChanged", "MetaBreakpointManager"),
    ("TriggeredCaptureUpload", "ModerationService"),
    ("MouseEnterStudioViewport", "MouseService"),
    ("MouseLeaveStudioViewport", "MouseService"),
    ("OverrideStateChanged", "PackageService"),
    ("OverridesCleared", "PackageService"),
    ("OnConvertToPackageResult", "PackageUIService"),
    ("OnOpenConvertToPackagePlugin", "PackageUIService"),
    ("ConfigurationChanged", "PartyEmulatorService"),
    ("CollisionGroupCollidableChanged", "PhysicsService"),
    ("RemoteRequireRequest", "PlatformLibraries"),
    ("RemoteRequireResponse", "PlatformLibraries"),
    ("PlayerHydration", "PlayerHydrationService"),
    ("CloudEditApplyEditsMessage", "Players"),
    ("PlayerAdded", "Players"),
    ("PlayerRemoving", "Players"),
    ("PromptGameServerAvatarReportEnrichment", "Players"),
    ("PromptGameServerReportEnrichment", "Players"),
    ("PromptGameServerTargetedChatReportEnrichment", "Players"),
    ("PromptReportServerEnrichmentAndScan", "Players"),
    ("RequestCloudEditKick", "Players"),
    ("RequestCloudEditShutdown", "Players"),
    ("TeamCreateServerMessage", "Players"),
    ("Connected", "PluginConnectionService"),
    ("CommandSentFromStudio", "RemoteCommandService"),
    ("OneshotCommandErrorFromRcc", "RemoteCommandService"),
    ("OneshotCommandResultFromRcc", "RemoteCommandService"),
    ("OneshotCommandSentFromStudio", "RemoteCommandService"),
    ("StandardOutMessageFromRcc", "RemoteCommandService"),
    ("StopSentFromStudio", "RemoteCommandService"),
    ("UpdateSentFromRcc", "RemoteCommandService"),
    ("UpdateSentFromStudio", "RemoteCommandService"),
    ("BroadcastRemoteCursorPositions", "RemoteCursorService"),
    ("RequestAllRemoteCursorPositionForScript", "RemoteCursorService"),
    ("UpdateClientRemoteCursorPosition", "RemoteCursorService"),
    ("DefaultLoadingGuiRemoved", "ReplicatedFirst"),
    ("FinishedReplicating", "ReplicatedFirst"),
    ("RemoveDefaultLoadingGuiSignal", "ReplicatedFirst"),
    ("BatchCreated", "RequestOrchestratorService"),
    ("BatchExhausted", "RequestOrchestratorService"),
    ("BatchResponseReceived", "RequestOrchestratorService"),
    ("BatchRetrying", "RequestOrchestratorService"),
    ("BatchSent", "RequestOrchestratorService"),
    ("CacheHit", "RequestOrchestratorService"),
    ("CacheItemAdded", "RequestOrchestratorService"),
    ("JitterStarted", "RequestOrchestratorService"),
    ("OperationCoalesced", "RequestOrchestratorService"),
    ("OperationEnqueued", "RequestOrchestratorService"),
    ("RomarkEndOfTest", "RomarkService"),
    ("Heartbeat", "RunService"),
    ("PostSimulation", "RunService"),
    ("PreAnimation", "RunService"),
    ("PreRender", "RunService"),
    ("PreSimulation", "RunService"),
    ("RenderStepped", "RunService"),
    ("RobloxGuiFocusedChanged", "RunService"),
    ("Stepped", "RunService"),
    ("RuntimeContentFail", "RuntimeContentService"),
    ("RuntimeContentQuery", "RuntimeContentService"),
    ("RuntimeContentShare", "RuntimeContentService"),
    ("FSTriggeredSignal", "SafetyService"),
    ("ScriptAdded", "ScriptChangeService"),
    ("ScriptBeingRemoved", "ScriptChangeService"),
    ("ScriptChanged", "ScriptChangeService"),
    ("ScriptFullNameChanged", "ScriptChangeService"),
    ("ScriptSourceChanged", "ScriptChangeService"),
    ("Error", "ScriptContext"),
    ("ErrorDetailed", "ScriptContext"),
    ("Resumed", "ScriptDebuggerService"),
    ("RequestData", "ScriptProfilerService"),
    ("SetProfilingState", "ScriptProfilerService"),
    ("MoveScriptsCompleted", "ScriptScannerService"),
    ("RequestKnownScriptGuids", "ScriptScannerService"),
    ("RequestMoveSuspiciousScripts", "ScriptScannerService"),
    ("SendKnownScriptGuids", "ScriptScannerService"),
    ("ServiceVisibilityChanged", "ServiceVisibilityService"),
    ("ServerUpdateEntities", "SlimReplicationService"),
    ("Status", "SmoothVoxelsUpgraderService"),
    ("CallInviteStateChanged", "SocialService"),
    ("IrisInviteInitiated", "SocialService"),
    ("ShareSheetClosed", "SocialService"),
    ("ClientLoggedEvent", "SoundService"),
    ("OpenAttenuationCurveEditorSignal", "SoundService"),
    ("OpenAudioCompressorEditorSignal", "SoundService"),
    ("OpenAudioEqualizerEditorSignal", "SoundService"),
    ("OpenDirectionalCurveEditorSignal", "SoundService"),
    ("RequestSttPlatformToken", "SoundService"),
    ("SttPlatformToken", "SoundService"),
    ("ImageImportedSignal", "StartPageService"),
    ("LocalGamesFromRegistryUpdatedSignal", "StartPageService"),
    ("RecentApiGamesFromRegistryUpdatedSignal", "StartPageService"),
    ("ThemeChanged", "Studio"),
    ("OnConvertToPackageResult", "StudioAssetService"),
    ("OnPromptSaveInstanceToRobloxAsync", "StudioAssetService"),
    ("OnPublishPackageResult", "StudioAssetService"),
    ("OnSaveToRoblox", "StudioAssetService"),
    ("OnUGCSubmitCompleted", "StudioAssetService"),
    ("FocusStateChanged", "StudioCameraService"),
    ("OnMouseCaptureBegin", "StudioCameraService"),
    ("OnMouseCaptureEnd", "StudioCameraService"),
    ("PointFocused", "StudioCameraService"),
    ("ShowCameraSpeed", "StudioCameraService"),
    ("UpdateUI", "StudioCameraService"),
    ("CurrentDeviceIdChanged", "StudioDeviceEmulatorService"),
    ("OrientationChanged", "StudioDeviceEmulatorService"),
    ("ConfigurationChanged", "StudioDeviceSimulatorService"),
    ("SimulatorRegistryChanged", "StudioDeviceSimulatorService"),
    ("GameNameUpdated", "StudioPublishService"),
    ("GamePublishCancelled", "StudioPublishService"),
    ("GamePublishFinished", "StudioPublishService"),
    ("OnPublishAttempt", "StudioPublishService"),
    ("OnSaveOrPublishPlaceToRoblox", "StudioPublishService"),
    ("OnImportFromRoblox", "StudioService"),
    ("OnOpenGameSettings", "StudioService"),
    ("OnOpenManagePackagePlugin", "StudioService"),
    ("OnPluginInstalledFromToolbox", "StudioService"),
    ("OnPluginInstalledFromWeb", "StudioService"),
    ("OnPublishAsPlugin", "StudioService"),
    ("OnSaveToRoblox", "StudioService"),
    ("PromptTransformPluginCheckEnable", "StudioService"),
    ("SaveLocallyAsComplete", "StudioService"),
    ("TeamCreateErrorStatus", "TeamCreatePublishService"),
    ("TeamCreatePlaceUploadRequest", "TeamCreatePublishService"),
    ("TeamCreatePlaceUploadResponse", "TeamCreatePublishService"),
    ("LocalPlayerArrivedFromTeleport", "TeleportService"),
    ("MenuTeleportAttempt", "TeleportService"),
    ("OpenExperienceDetailsPrompt", "TeleportService"),
    ("ReconnectTeleportInitFailed", "TeleportService"),
    ("SendVIPData", "TeleportService"),
    ("TeleportInProgress", "TeleportService"),
    ("TeleportInitFailedInternal", "TeleportService"),
    ("ClientToServerChatableUserCountRequestSignal", "TextChatService"),
    ("ClientToServerMessageReplicateSignalV2", "TextChatService"),
    ("ClientToServerMessageReplicateSignalV3", "TextChatService"),
    ("ClientToServerMessageReplicateSignalV4", "TextChatService"),
    ("ClientToServerUniverseChatMessageSignalV1", "TextChatService"),
    ("ClientToServerUniverseChatMessageSignalV2", "TextChatService"),
    ("OnUserChatSettingUpdateServer", "TextChatService"),
    ("ServerToClientChatActionReplicateSignal", "TextChatService"),
    ("ServerToClientChatableUserCountResponseSignal", "TextChatService"),
    ("ServerToClientMessageReplicateSignal", "TextChatService"),
    ("ServerToClientMessageReplicateSignalV2", "TextChatService"),
    ("ServerToClientPresetChatConfigChangedSignal", "TextChatService"),
    ("ServerToClientPresetChatUserAccessChangedSignal", "TextChatService"),
    ("ServerToClientUniverseChatChannelAllocatedSignalV1", "TextChatService"),
    ("ServerToClientUniverseChatMessageSignalV1", "TextChatService"),
    ("UserMessageIntentSentRemote", "TextChatService"),
    ("GenerationNotificationSignal", "TextureGenerationService"),
    ("PreviewNotificationSignal", "TextureGenerationService"),
    ("DeviceRotationChanged", "UserInputService"),
    ("GamepadConnected", "UserInputService"),
    ("GamepadDisconnected", "UserInputService"),
    ("InputBegan", "UserInputService"),
    ("InputChanged", "UserInputService"),
    ("InputEnded", "UserInputService"),
    ("JumpRequest", "UserInputService"),
    ("LastInputTypeChanged", "UserInputService"),
    ("PointerAction", "UserInputService"),
    ("StatusBarTapped", "UserInputService"),
    ("TextBoxFocusReleased", "UserInputService"),
    ("TextBoxFocused", "UserInputService"),
    ("TouchEnded", "UserInputService"),
    ("TouchLongPress", "UserInputService"),
    ("TouchMoved", "UserInputService"),
    ("TouchPan", "UserInputService"),
    ("TouchPinch", "UserInputService"),
    ("TouchRotate", "UserInputService"),
    ("TouchStarted", "UserInputService"),
    ("TouchSwipe", "UserInputService"),
    ("TouchTap", "UserInputService"),
    ("TouchTapInWorld", "UserInputService"),
    ("WindowFocusReleased", "UserInputService"),
    ("WindowFocused", "UserInputService"),
    ("NavigationRequested", "VRService"),
    ("UserCFrameChanged", "VRService"),
    ("UserCFrameEnabled", "VRService"),
    ("BroadcastScriptChangesSubmitted", "VersionControlService"),
    ("CommitRejectedInfo", "VersionControlService"),
    ("LockedScriptBatchCommit", "VersionControlService"),
    ("RequestAllEditorsSignal", "VersionControlService"),
    ("ScriptBatchCommit", "VersionControlService"),
    ("ScriptChangesSubmitted", "VersionControlService"),
    ("ScriptEditorAdded", "VersionControlService"),
    ("ScriptEditorRemoved", "VersionControlService"),
    ("ScriptStartEdit", "VersionControlService"),
    ("ScriptStopEdit", "VersionControlService"),
    ("GameStreamingResolutionReady", "VideoService"),
    ("PlaybackReport", "VideoService"),
    ("ACSCleanup", "VoiceChatService"),
    ("ClientRetryJoin", "VoiceChatService"),
    ("ClientRetryJoinWithConfig", "VoiceChatService"),
    ("ClientStreamSwitchAck", "VoiceChatService"),
    ("FetchUserTurnAuthOperationFailed", "VoiceChatService"),
    ("JoinedVoice", "VoiceChatService"),
    ("JoinedVoiceV2", "VoiceChatService"),
    ("PublishStateChange", "VoiceChatService"),
    ("PublishingHandshakeAcked", "VoiceChatService"),
    ("PublishingHandshakeAckedWithBothSdp", "VoiceChatService"),
    ("PublishingHandshakeAckedWithCompressedSdp", "VoiceChatService"),
    ("PublishingHandshakeCompleted", "VoiceChatService"),
    ("PublishingHandshakeInitiated", "VoiceChatService"),
    ("PublishingHandshakeInitiatedWithBothSdp", "VoiceChatService"),
    ("PublishingHandshakeInitiatedWithCompressedSdp", "VoiceChatService"),
    ("ReJoinedVoice", "VoiceChatService"),
    ("ReJoinedVoiceV2", "VoiceChatService"),
    ("RelayCandidatesGathered", "VoiceChatService"),
    ("SsrcUserIdMappingUpdate", "VoiceChatService"),
    ("SubscribeStateChange", "VoiceChatService"),
    ("SubscriberAudioQualitySample", "VoiceChatService"),
    ("SubscriptionFeedStarted", "VoiceChatService"),
    ("SubscriptionHandshakeAcked", "VoiceChatService"),
    ("SubscriptionHandshakeAckedWithBothSdp", "VoiceChatService"),
    ("SubscriptionHandshakeAckedWithCompressedSdp", "VoiceChatService"),
    ("SubscriptionHandshakeCompleted", "VoiceChatService"),
    ("SubscriptionHandshakeInitiated", "VoiceChatService"),
    ("SubscriptionHandshakeInitiatedWithBothSdp", "VoiceChatService"),
    ("SubscriptionHandshakeInitiatedWithCompressedSdp", "VoiceChatService"),
    ("SubscriptionReset", "VoiceChatService"),
    ("UpdateTurnAuthInfoRequest", "VoiceChatService"),
    ("UserTurnAuth", "VoiceChatService"),
    ("UserTurnAuthV2", "VoiceChatService"),
    ("VoiceChatClientVoiceCapability", "VoiceChatService"),
    ("VoiceChatClientVoiceCapabilityWithConfig", "VoiceChatService"),
    ("VoiceChatPlayerMuteStateChangedClientToServer", "VoiceChatService"),
    ("VoiceChatPlayerMuteStateChangedServerToClient", "VoiceChatService"),
    ("VoiceChatSampleTaggedEventClientToServer", "VoiceChatService"),
    ("VoiceChatSampleTaggedEventServerToClient", "VoiceChatService"),
    ("VoiceChatSubscriptionInitialBatchEmpty", "VoiceChatService"),
    ("VoiceChatplayerMuteStatusChangedEvent", "VoiceChatService"),
    ("VoiceMigration", "VoiceChatService"),
    ("VoiceSetupFailed", "VoiceChatService"),
    ("OnJavaScriptCall", "WebViewService"),
    ("OnWindowClosed", "WebViewService"),
    ("OnWindowStateChanged", "WindowProtocolService"),
    ("PersistentLoaded", "Workspace"),
    ("SendServerTime", "Workspace"),];

// ------------------------------------------------------------------ state

#[derive(Default)]
struct State {
    /// Session output already turned into history / MessageOut.
    seen: usize,
    /// GetLogHistory: (message, MessageType value, unix time).
    history: Vec<(String, u32, f64)>,
    logger_paths: HashMap<Ref, String>,
    /// CustomEvent → its receivers (Source links), parented or not.
    receivers: HashMap<Ref, Vec<Ref>>,
    http_hint_shown: bool,
    sim_hooked: bool,
    /// The DataModel's services at the last observed tree revision.
    services: Option<((Ref, u64), HashSet<Ref>)>,
    /// Cached `(InstanceCount, PrimitivesCount)` by `(doc_id, tree_revision)`.
    /// Both are pure functions of the tree shape, so a cache hit avoids
    /// walking the whole DataModel / Workspace on every Stats read.
    stats_counts: Option<((u64, u64), (i64, i64))>,
    last_step: Option<Instant>,
    frame_time: f64,
    step_started: Option<Instant>,
    heartbeat_time: f64,
    physics_prev: (f64, u64),
    physics_step: f64,
    /// HttpService:CreateWebStreamClient's clients (their objects' Refs).
    streams: Streams,
    /// DataModel:DefineFastFlag and friends (services_core.rs).
    fast_flags: core_members::FastFlags,
    /// ScriptEditorService documents (editor_docs below).
    editor: EditorSvc,
    /// Selection service's current selection.
    selection: Vec<Ref>,
    /// Selection:AddFocusCallback registrations (never fired headless).
    focus_callbacks: Vec<Value>,
    /// ScriptDebuggerService breakpoint registry: (script, line).
    breakpoints: Vec<(Ref, i64)>,
    /// AuroraService prediction bookkeeping (no rollback physics exists in
    /// this client; the tracked set and step counters are real).
    aurora_step: i64,
    aurora_predicted: Vec<Ref>,
    aurora_lag: f64,
    aurora_recording: bool,
    aurora_recorded_steps: i64,
    /// DeferredAssetManagerService status tracking over the core asset
    /// fetch state (queue size / failures cursor / status generation).
    prefetch_cursor: u64,
    prefetch_gen: u64,
    prefetch_status: u32,
    prefetch_seen: bool,
    /// WebViewService window state (the host owns the real view).
    wv_open: bool,
    wv_url: String,
    wv_visible: bool,
    /// ExperienceService.LaunchExperience attempts (place ids) the
    /// UniversalApp asked for; the host polls and joins (universal_app.rs).
    exp_launches: Vec<u64>,
    /// AccountService.MagicLogin was called: the host opens sign-in.
    magic_login: bool,
}

/// The host-provided system WebView behind WebViewService (the Android
/// app's WebViewBridge; absent on other platforms, where IsAvailable
/// stays false and the arms are validated no-ops).
pub trait WebViewHost: Send + Sync {
    fn available(&self) -> bool;
    fn open(&self, url: &str, visible: bool);
    fn load_url(&self, url: &str);
    fn set_visible(&self, visible: bool);
    fn close(&self);
    /// Page JavaScript calls queued since the last pump.
    fn take_js_calls(&self) -> Vec<String>;
}

static WEBVIEW_HOST: std::sync::Mutex<Option<std::sync::Arc<dyn WebViewHost>>> = std::sync::Mutex::new(None);

/// Registers the platform WebView host (the Android app, at startup,
/// when its Java bridge loaded).
pub fn set_webview_host(host: std::sync::Arc<dyn WebViewHost>) {
    if let Ok(mut h) = WEBVIEW_HOST.lock() {
        *h = Some(host);
    }
}

/// Drains the place ids ExperienceService.LaunchExperience recorded
/// (the UniversalApp home's play button; the editor joins them).
pub fn take_exp_launches(lua: &Lua) -> Vec<u64> {
    match state(lua) {
        Ok(mut st) => std::mem::take(&mut st.exp_launches),
        Err(_) => Vec::new(),
    }
}

/// Whether AccountService.MagicLogin was called since the last take.
pub fn take_magic_login(lua: &Lua) -> bool {
    match state(lua) {
        Ok(mut st) => std::mem::take(&mut st.magic_login),
        Err(_) => false,
    }
}

fn webview_host() -> Option<std::sync::Arc<dyn WebViewHost>> {
    WEBVIEW_HOST.lock().ok().and_then(|h| h.clone())
}

/// A WebStreamClient: its connection (`stream` module) and state.
struct StreamObj {
    kind: stream::Kind,
    /// The connection, once started (a plugin's HTTP permission prompt
    /// may still be up: `waiting`).
    id: Option<u64>,
    /// Enum.WebStreamClientState: Connecting 0, Open 1, Error 2, Closed 3.
    state: u32,
    /// The script that made it (its plugin's unload closes it).
    owner: Option<Ref>,
    /// (plugin Name, request) while the plugin's HTTP permission is pending.
    waiting: Option<(String, stream::Request)>,
    /// A WebSocketService client (Opened carries no arguments there and an
    /// error reports as Closed; see pump_streams).
    ws: bool,
}

#[derive(Default)]
struct Streams(HashMap<Ref, StreamObj>);

impl Drop for Streams {
    /// The VM went away: its connections end.
    fn drop(&mut self) {
        for o in self.0.values() {
            if let Some(id) = o.id {
                stream::forget(id);
            }
        }
    }
}

fn state(lua: &Lua) -> mlua::Result<mlua::AppDataRefMut<'_, State>> {
    lua.app_data_mut::<State>().ok_or_else(|| rt_err("services domain not installed"))
}

fn impl_fn(lua: &Lua, name: &str) -> mlua::Result<Function> {
    let t: Table = lua.named_registry_value("svc_impl")?;
    t.get(name)
}

fn lcall(lua: &Lua, name: &str, args: impl mlua::IntoLuaMulti) -> mlua::Result<MultiValue> {
    impl_fn(lua, name)?.call(args)
}

fn ok(v: Value) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_iter([v]))
}
fn nothing() -> mlua::Result<MultiValue> {
    Ok(MultiValue::new())
}
fn s(lua: &Lua, v: impl AsRef<[u8]>) -> mlua::Result<Value> {
    Ok(Value::String(lua.create_string(v)?))
}

fn capability(what: &str, name: &str, cap: &str) -> mlua::Error {
    rt_err(format!("The current thread cannot {what} '{name}' (lacking capability {cap})"))
}

fn class_of(lua: &Lua, r: Ref) -> mlua::Result<String> {
    Ok(inst_meta(lua, r)?.0)
}

fn rest(args: &MultiValue) -> MultiValue {
    args.iter().skip(1).cloned().collect()
}

/// An argument's buffer bytes, or Studio's "Argument N missing or nil".
fn buffer_arg(args: &MultiValue, i: usize) -> mlua::Result<Vec<u8>> {
    match arg(args, i) {
        Value::Buffer(b) => Ok(b.to_vec()),
        _ => Err(rt_err(format!("Argument {i} missing or nil"))),
    }
}

/// An EnumItem argument of `enum_name` (or its number / name), as its value.
fn float_arg(args: &MultiValue, i: usize) -> mlua::Result<f64> {
    match arg(args, i) {
        Value::Number(n) => Ok(n),
        Value::Integer(n) => Ok(n as f64),
        Value::Nil => Err(rt_err(format!("Argument {i} missing or nil"))),
        v => Err(rt_err(format!("Unable to cast {} to float", v.type_name()))),
    }
}

fn bool_arg(args: &MultiValue, i: usize) -> mlua::Result<bool> {
    match arg(args, i) {
        Value::Boolean(b) => Ok(b),
        Value::Nil => Err(rt_err(format!("Argument {i} missing or nil"))),
        v => Err(rt_err(format!("Unable to cast {} to bool", v.type_name()))),
    }
}

fn str_arg(args: &MultiValue, i: usize) -> mlua::Result<String> {
    match arg(args, i) {
        Value::String(s) => Ok(s.to_str()?.to_string()),
        Value::Nil => Err(rt_err(format!("Argument {i} missing or nil"))),
        v => Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
    }
}

fn int64_arg(args: &MultiValue, i: usize) -> mlua::Result<i64> {
    match arg(args, i) {
        Value::Integer(n) => Ok(n),
        Value::Number(n) => Ok(n as i64),
        Value::Nil => Err(rt_err(format!("Argument {i} missing or nil"))),
        v => Err(rt_err(format!("Unable to cast {} to int64", v.type_name()))),
    }
}

fn vec3_arg(args: &MultiValue, i: usize) -> mlua::Result<()> {
    let v = arg(args, i);
    match &v {
        Value::Nil => Err(rt_err(format!("Argument {i} missing or nil"))),
        _ if opt_ud::<crate::ltypes::LVector3>(&v).is_some() => Ok(()),
        _ => Err(rt_err(format!("Unable to cast {} to Vector3", v.type_name()))),
    }
}

fn vec2_arg(args: &MultiValue, i: usize) -> mlua::Result<()> {
    let v = arg(args, i);
    match &v {
        Value::Nil => Err(rt_err(format!("Argument {i} missing or nil"))),
        _ if opt_ud::<crate::ltypes::LVector2>(&v).is_some() || matches!(v, Value::Vector(_)) => Ok(()),
        _ => Err(rt_err(format!("Unable to cast {} to Vector2", v.type_name()))),
    }
}

fn cframe_arg(args: &MultiValue, i: usize) -> mlua::Result<()> {
    let v = arg(args, i);
    match &v {
        Value::Nil => Err(rt_err(format!("Argument {i} missing or nil"))),
        _ if opt_ud::<crate::ltypes::LCFrame>(&v).is_some() => Ok(()),
        _ => Err(rt_err(format!("Unable to cast {} to CFrame", v.type_name()))),
    }
}

fn vec3_value(args: &MultiValue, i: usize) -> mlua::Result<glam::Vec3> {
    let v = arg(args, i);
    match &v {
        Value::Nil => Err(rt_err(format!("Argument {i} missing or nil"))),
        _ => opt_ud::<crate::ltypes::LVector3>(&v).map(|x| x.0)
            .ok_or_else(|| rt_err(format!("Unable to cast {} to Vector3", v.type_name()))),
    }
}

fn cframe_value(args: &MultiValue, i: usize) -> mlua::Result<rustudio_core::math::Xform> {
    let v = arg(args, i);
    match &v {
        Value::Nil => Err(rt_err(format!("Argument {i} missing or nil"))),
        _ => opt_ud::<crate::ltypes::LCFrame>(&v).map(|x| x.0)
            .ok_or_else(|| rt_err(format!("Unable to cast {} to CFrame", v.type_name()))),
    }
}

fn binary_arg(args: &MultiValue, i: usize) -> mlua::Result<Vec<u8>> {
    match arg(args, i) {
        Value::String(s) => Ok(s.as_bytes().to_vec()),
        Value::Buffer(b) => Ok(b.to_vec()),
        Value::Nil => Err(rt_err(format!("Argument {i} missing or nil"))),
        v => Err(rt_err(format!("Unable to cast {} to BinaryString", v.type_name()))),
    }
}

/// An EditableMesh argument and its triangle soup (UGCValidationService).
/// UGCValidationService.AreInstanceTreesEquivalent: same class, name,
/// properties and children recursively (bounded; the LuaApp's avatar
/// validation compares freshly built rigs, so structure is the signal).
fn trees_equivalent(d: &rustudio_core::doc::Document, a: Ref, b: Ref, budget: &mut usize) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    let (ia, ib) = match (d.dom.get_by_ref(a), d.dom.get_by_ref(b)) {
        (Some(x), Some(y)) => (x, y),
        _ => return false,
    };
    if ia.class != ib.class || ia.name != ib.name || ia.properties.len() != ib.properties.len() {
        return false;
    }
    for (k, v) in ia.properties.iter() {
        match ib.properties.get(k) {
            Some(w) if format!("{v:?}") == format!("{w:?}") => {}
            _ => return false,
        }
    }
    let (ca, cb) = (ia.children().to_vec(), ib.children().to_vec());
    ca.len() == cb.len() && ca.iter().zip(cb.iter()).all(|(x, y)| trees_equivalent(d, *x, *y, budget))
}

fn editable_mesh_arg(args: &MultiValue, i: usize) -> mlua::Result<(Ref, rustudio_core::mesh::MeshData)> {
    let r = opt_inst(&arg(args, i)).ok_or_else(|| rt_err(format!("Argument {i} missing or nil")))?;
    let data = crate::runtime::editable::editable_mesh_data(r)
        .ok_or_else(|| rt_err("Unable to cast value to EditableMesh"))?;
    Ok((r, data))
}

/// Distinct positions of a triangle soup, in first-seen order.
fn unique_positions(data: &rustudio_core::mesh::MeshData) -> Vec<glam::Vec3> {
    let mut out: Vec<glam::Vec3> = Vec::new();
    for p in &data.positions {
        if !out.contains(p) {
            out.push(*p);
        }
    }
    out
}

/// Distinct UVs of a triangle soup, as raw component bits.
fn unique_uv_bits(data: &rustudio_core::mesh::MeshData) -> std::collections::HashSet<(u32, u32)> {
    data.uvs.iter().map(|u| (u.x.to_bits(), u.y.to_bits())).collect()
}

/// A Lua array of Vector2s (UGCValidationService reference UV lists).
fn vec2_list(args: &MultiValue, i: usize) -> mlua::Result<Vec<glam::Vec2>> {
    let t = match arg(args, i) {
        Value::Table(t) => t,
        Value::Nil => return Err(rt_err(format!("Argument {i} missing or nil"))),
        v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
    };
    let mut out = Vec::new();
    for item in t.sequence_values::<Value>() {
        let item = item?;
        if let Some(u) = opt_ud::<crate::ltypes::LVector2>(&item) {
            out.push(u.0);
        } else if let Value::Vector(vec) = item {
            out.push(glam::Vec2::new(vec.x(), vec.y()));
        }
    }
    Ok(out)
}

fn enum_arg(args: &MultiValue, i: usize, enum_name: &str) -> mlua::Result<u32> {
    let v = arg(args, i);
    if let Some(e) = opt_ud::<LEnumItem>(&v) {
        if e.enum_type == enum_name {
            return Ok(e.value);
        }
        return Err(rt_err(format!("Unable to cast EnumItem to {enum_name}")));
    }
    let valid = |n: u32| LEnumItem::from_value(enum_name, n).is_some();
    match v {
        Value::Integer(n) if n >= 0 && valid(n as u32) => Ok(n as u32),
        Value::Number(n) if n >= 0.0 && n.fract() == 0.0 && valid(n as u32) => Ok(n as u32),
        Value::Integer(_) | Value::Number(_) => Err(rt_err(format!("Unable to cast double to {enum_name}"))),
        Value::String(st) => {
            let name = st.to_str()?.to_string();
            rustudio_core::doc::db()
                .enums
                .get(enum_name)
                .and_then(|e| e.items.get(name.as_str()).copied())
                .ok_or_else(|| rt_err(format!("Unable to cast string \"{name}\" to {enum_name}")))
        }
        _ => Err(rt_err(format!("Argument {i} missing or nil"))),
    }
}

fn enum_val(lua: &Lua, enum_name: &str, value: u32) -> mlua::Result<Value> {
    match LEnumItem::from_value(enum_name, value) {
        Some(e) => enum_value(lua, e),
        None => Ok(Value::Nil),
    }
}

// ------------------------------------------------------------------ calls

pub fn call(lua: &Lua, name: &str, this: Ref, args: &MultiValue) -> Option<mlua::Result<MultiValue>> {
    if !METHODS.iter().any(|(m, _)| *m == name) {
        return None;
    }
    let class = match class_of(lua, this) {
        Ok(c) => c,
        Err(e) => return Some(Err(e)),
    };
    let owner = METHODS
        .iter()
        .find(|(m, b)| *m == name && rustudio_core::doc::is_a(&class, b))
        .map(|(_, b)| *b)?;
    Some(call_inner(lua, name, owner, &class, this, args))
}


// ------------------------------------------------------- ScriptEditorService
// The editor-document services plugins drive (OpenScript and friends):
// documents are ScriptDocument instances (parentless, like Studio's);
// a script's document mirrors its Source, a StringValue document its
// Value, a TextDocument document its TextContent, and a temporary
// document its own buffer. Selections are (cursorLine, cursorChar,
// anchorLine, anchorChar), 0-based like Studio's Position.

#[derive(Default)]
struct EditorSvc {
    docs: Vec<Ref>,
    kind: HashMap<Ref, DocKind>,
    buffers: HashMap<Ref, String>,
    uris: HashMap<String, String>,
    doc_uri: HashMap<Ref, String>,
    service: Option<Ref>,
    active: Option<Ref>,
    command_bar: HashSet<Ref>,
    autocomplete: HashMap<String, Value>,
    analysis: HashMap<String, Value>,
    sel: HashMap<Ref, (i64, i64, i64, i64)>,
    reasons: HashMap<Ref, Vec<String>>,
}

#[derive(Clone, Copy)]
enum DocKind {
    Script(Ref),
    StringValue(Ref),
    TextDocument(Ref),
    Temp,
}

fn line_starts(text: &str) -> Vec<usize> {
    let mut v = vec![0usize];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            v.push(i + 1);
        }
    }
    v
}

fn pos_to_offset(text: &str, line: i64, ch: i64) -> usize {
    let starts = line_starts(text);
    let li = (line.max(0) as usize).min(starts.len() - 1);
    let start = starts[li];
    let line_end = if li + 1 < starts.len() { starts[li + 1] } else { text.len() };
    let content_end = if line_end > start && text.as_bytes()[line_end - 1] == b'\n' { line_end - 1 } else { line_end };
    let mut off = start + (ch.max(0) as usize).min(content_end - start);
    while off < content_end && !text.is_char_boundary(off) {
        off += 1;
    }
    off
}

fn replace_range(text: &str, sl: i64, sc: i64, el: i64, ec: i64, new: &str) -> String {
    let a = pos_to_offset(text, sl, sc);
    let b = pos_to_offset(text, el, ec);
    let (a, b) = if a <= b { (a, b) } else { (b, a) };
    let mut out = String::with_capacity(text.len() + new.len());
    out.push_str(&text[..a]);
    out.push_str(new);
    out.push_str(&text[b..]);
    out
}

fn get_line_text(text: &str, line: i64) -> String {
    let starts = line_starts(text);
    let li = line.max(0) as usize;
    if li >= starts.len() {
        return String::new();
    }
    let start = starts[li];
    let end = if li + 1 < starts.len() { starts[li + 1] } else { text.len() };
    let mut s = &text[start..end];
    if s.ends_with('\n') {
        s = &s[..s.len() - 1];
    }
    if s.ends_with('\r') {
        s = &s[..s.len() - 1];
    }
    s.to_string()
}

fn long_bracket_level(b: &[u8], at: usize) -> Option<usize> {
    if at >= b.len() || b[at] != b'[' {
        return None;
    }
    let mut j = at + 1;
    let mut level = 0usize;
    while j < b.len() && b[j] == b'=' {
        level += 1;
        j += 1;
    }
    if j < b.len() && b[j] == b'[' {
        Some(level)
    } else {
        None
    }
}

fn long_close(level: usize) -> Vec<u8> {
    let mut v = vec![b']'];
    v.extend(std::iter::repeat(b'=').take(level));
    v.push(b']');
    v
}

/// ScriptEditorService:StripComments: comments become spaces (newlines
/// kept, so line numbers survive); strings are left alone.
fn strip_comments(code: &str) -> String {
    let b = code.as_bytes();
    let n = b.len();
    let mut out: Vec<u8> = Vec::with_capacity(n);
    let mut i = 0usize;
    while i < n {
        if b[i] == b'-' && i + 1 < n && b[i + 1] == b'-' {
            if let Some(level) = long_bracket_level(b, i + 2) {
                let close = long_close(level);
                let open_len = 2 + 1 + level + 1;
                out.extend(std::iter::repeat(b' ').take(open_len));
                i += open_len;
                while i < n {
                    if b[i..].starts_with(&close) {
                        out.extend(std::iter::repeat(b' ').take(close.len()));
                        i += close.len();
                        break;
                    }
                    out.push(if b[i] == b'\n' { b'\n' } else { b' ' });
                    i += 1;
                }
            } else {
                while i < n && b[i] != b'\n' {
                    out.push(b' ');
                    i += 1;
                }
            }
        } else if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            out.push(b[i]);
            i += 1;
            while i < n {
                out.push(b[i]);
                let c = b[i];
                i += 1;
                if c == b'\\' && i < n {
                    out.push(b[i]);
                    i += 1;
                } else if c == q {
                    break;
                }
            }
        } else if b[i] == b'[' {
            if let Some(level) = long_bracket_level(b, i) {
                let close = long_close(level);
                let open_len = 1 + level + 1;
                out.extend_from_slice(&b[i..i + open_len]);
                i += open_len;
                while i < n {
                    if b[i..].starts_with(&close) {
                        out.extend_from_slice(&close);
                        i += close.len();
                        break;
                    }
                    out.push(b[i]);
                    i += 1;
                }
            } else {
                out.push(b[i]);
                i += 1;
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn int_val(v: &Value) -> i64 {
    match v {
        Value::Integer(n) => *n,
        Value::Number(n) => *n as i64,
        _ => 0,
    }
}

fn int_arg(args: &MultiValue, i: usize) -> i64 {
    int_val(&arg(args, i))
}

fn backing_of(kind: DocKind) -> Option<(Ref, &'static str)> {
    match kind {
        DocKind::Script(r) => Some((r, "Source")),
        DocKind::StringValue(r) => Some((r, "Value")),
        DocKind::TextDocument(r) => Some((r, "TextContent")),
        DocKind::Temp => None,
    }
}

fn doc_text(lua: &Lua, doc: Ref) -> mlua::Result<String> {
    let kind = state(lua)?.editor.kind.get(&doc).copied();
    Ok(match kind {
        Some(DocKind::Temp) => state(lua)?.editor.buffers.get(&doc).cloned().unwrap_or_default(),
        Some(k) => {
            let (backing, prop) = backing_of(k).unwrap();
            let w = world(lua)?;
            match w.d().prop(backing, prop) {
                Some(Variant::String(s)) => s.to_string(),
                _ => String::new(),
            }
        }
        None => String::new(),
    })
}

fn set_doc_text(lua: &Lua, doc: Ref, text: &str) -> mlua::Result<()> {
    let kind = state(lua)?.editor.kind.get(&doc).copied();
    match kind {
        Some(DocKind::Temp) => {
            state(lua)?.editor.buffers.insert(doc, text.to_string());
        }
        Some(k) => {
            let (backing, prop) = backing_of(k).unwrap();
            let mut w = world(lua)?;
            let d = w.dm();
            d.set_prop_live(backing, rbx_dom_weak::ustr(prop), Variant::String(text.into()));
        }
        None => {}
    }
    Ok(())
}

fn find_doc_for_backing(lua: &Lua, backing: Ref) -> mlua::Result<Option<Ref>> {
    let st = state(lua)?;
    Ok(st
        .editor
        .kind
        .iter()
        .find(|(_, k)| matches!(k, DocKind::Script(r) | DocKind::StringValue(r) | DocKind::TextDocument(r) if *r == backing))
        .map(|(d, _)| *d))
}

fn create_script_doc(lua: &Lua, kind: DocKind) -> mlua::Result<Ref> {
    let doc = crate::runtime::ext::create_any(lua, "ScriptDocument")?;
    {
        let mut st = state(lua)?;
        st.editor.kind.insert(doc, kind);
        st.editor.docs.push(doc);
    }
    Ok(doc)
}

fn activate_doc(lua: &Lua, svc: Ref, doc: Ref, fire_open: bool) -> mlua::Result<()> {
    let prev = {
        let mut st = state(lua)?;
        st.editor.service = Some(svc);
        let p = st.editor.active;
        st.editor.active = Some(doc);
        p
    };
    if fire_open {
        let v = inst_value(lua, doc)?;
        world(lua)?.fire(svc, "TextDocumentDidOpen", vec![v]);
    }
    if prev != Some(doc) {
        let v = inst_value(lua, doc)?;
        world(lua)?.fire(svc, "ActiveScriptDocumentChanged", vec![v]);
    }
    Ok(())
}

fn doc_changed(lua: &Lua, doc: Ref, text: &str) -> mlua::Result<()> {
    let svc = state(lua)?.editor.service;
    if let Some(svc) = svc {
        if !svc.is_none() {
            let v = inst_value(lua, doc)?;
            let txt = s(lua, text)?;
            world(lua)?.fire(svc, "TextDocumentDidChange", vec![v, txt]);
        }
    }
    Ok(())
}

fn edit_from_table(t: &Table) -> Option<(i64, i64, i64, i64, String)> {
    let text = ["NewText", "newText", "Text", "text"]
        .iter()
        .find_map(|k| t.get::<Value>(*k).ok())
        .and_then(|v| match v {
            Value::String(s) => s.to_str().ok().map(|c| c.to_string()),
            _ => None,
        })?;
    let gi = |tab: &Table, a: &str, b: &str| tab.get::<Value>(a).ok().or_else(|| tab.get::<Value>(b).ok()).map(|v| int_val(&v));
    if let (Some(sl), Some(sc), Some(el), Some(ec)) = (
        gi(t, "StartLine", "startLine"),
        gi(t, "StartCharacter", "startCharacter"),
        gi(t, "EndLine", "endLine"),
        gi(t, "EndCharacter", "endCharacter"),
    ) {
        return Some((sl, sc, el, ec, text));
    }
    let range = t.get::<Value>("Range").or_else(|_| t.get::<Value>("range")).ok();
    if let Some(Value::Table(r)) = range {
        let start = r.get::<Value>("Start").or_else(|_| r.get::<Value>("start")).ok();
        let end = r.get::<Value>("End").or_else(|_| r.get::<Value>("end")).ok();
        if let (Some(Value::Table(st)), Some(Value::Table(en))) = (start, end) {
            if let (Some(sl), Some(sc), Some(el), Some(ec)) = (
                gi(&st, "Line", "line"),
                gi(&st, "Character", "character"),
                gi(&en, "Line", "line"),
                gi(&en, "Character", "character"),
            ) {
                return Some((sl, sc, el, ec, text));
            }
        }
        if let (Some(sl), Some(sc), Some(el), Some(ec)) = (
            gi(&r, "StartLine", "startLine"),
            gi(&r, "StartCharacter", "startCharacter"),
            gi(&r, "EndLine", "endLine"),
            gi(&r, "EndCharacter", "endCharacter"),
        ) {
            return Some((sl, sc, el, ec, text));
        }
    }
    None
}

fn apply_edits(lua: &Lua, doc: Ref, edits: &Value) -> mlua::Result<()> {
    let Value::Table(t) = edits else { return Ok(()) };
    let mut list: Vec<(i64, i64, i64, i64, String)> = Vec::new();
    for i in 1..=t.raw_len() {
        if let Ok(Value::Table(e)) = t.raw_get::<Value>(i) {
            if let Some(edit) = edit_from_table(&e) {
                list.push(edit);
            }
        }
    }
    if list.is_empty() {
        return Ok(());
    }
    list.sort_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));
    let mut text = doc_text(lua, doc)?;
    for (sl, sc, el, ec, new) in &list {
        text = replace_range(&text, *sl, *sc, *el, *ec, new);
    }
    set_doc_text(lua, doc, &text)?;
    doc_changed(lua, doc, &text)
}

fn open_backing_doc(lua: &Lua, svc: Ref, kind: DocKind, backing: Ref) -> mlua::Result<Value> {
    match find_doc_for_backing(lua, backing)? {
        Some(doc) => {
            activate_doc(lua, svc, doc, false)?;
            inst_value(lua, doc)
        }
        None => {
            let doc = create_script_doc(lua, kind)?;
            activate_doc(lua, svc, doc, true)?;
            inst_value(lua, doc)
        }
    }
}

fn editor_call(lua: &Lua, name: &str, this: Ref, args: &MultiValue) -> mlua::Result<MultiValue> {
    security::check_method_identity(lua, "ScriptEditorService", name)?;
    match name {
        "GetEditorSource" => {
            let script = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            let text = {
                let w = world(lua)?;
                match w.d().prop(script, "Source") {
                    Some(Variant::String(s)) => s.to_string(),
                    _ => String::new(),
                }
            };
            ok(s(lua, &text)?)
        }
        "UpdateSourceAsync" => {
            let script = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            let cb = match arg(args, 2) {
                Value::Function(f) => f,
                _ => return Err(rt_err("Argument 2 missing or nil")),
            };
            let old = {
                let w = world(lua)?;
                match w.d().prop(script, "Source") {
                    Some(Variant::String(s)) => s.to_string(),
                    _ => String::new(),
                }
            };
            let newv: Value = cb.call(old)?;
            let new_text = match newv {
                Value::String(s) => s.to_str()?.to_string(),
                _ => return Err(rt_err("UpdateSourceAsync callback must return a string")),
            };
            let mut w = world(lua)?;
            let d = w.dm();
            d.set_prop_live(script, rbx_dom_weak::ustr("Source"), Variant::String(new_text.into()));
            Ok(MultiValue::new())
        }
        "OpenScriptDocumentAsync" => {
            let script = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            ok(open_backing_doc(lua, this, DocKind::Script(script), script)?)
        }
        "OpenStringValueDocumentAsync" => {
            let sv = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            ok(open_backing_doc(lua, this, DocKind::StringValue(sv), sv)?)
        }
        "OpenTextDocumentAsync" => {
            let td = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            ok(open_backing_doc(lua, this, DocKind::TextDocument(td), td)?)
        }
        "OpenTemporaryDocumentAsync" => {
            let id = arg_str(args, 1, "string").unwrap_or_default();
            let content = arg_str(args, 2, "string").unwrap_or_default();
            let doc = create_script_doc(lua, DocKind::Temp)?;
            {
                let mut st = state(lua)?;
                st.editor.buffers.insert(doc, content);
                st.editor.doc_uri.insert(doc, id.clone());
                if id == "CommandBar" {
                    st.editor.command_bar.insert(doc);
                }
            }
            activate_doc(lua, this, doc, true)?;
            ok(inst_value(lua, doc)?)
        }
        "FindScriptDocument" => {
            let script = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            match find_doc_for_backing(lua, script)? {
                Some(doc) => ok(inst_value(lua, doc)?),
                None => ok(Value::Nil),
            }
        }
        "GetScriptDocuments" => {
            let docs = state(lua)?.editor.docs.clone();
            let t = lua.create_table()?;
            for (i, doc) in docs.iter().enumerate() {
                t.raw_set(i + 1, inst_value(lua, *doc)?)?;
            }
            ok(Value::Table(t))
        }
        "GetActiveScriptDocument" => {
            let active = state(lua)?.editor.active;
            match active {
                Some(doc) if !doc.is_none() => ok(inst_value(lua, doc)?),
                _ => ok(Value::Nil),
            }
        }
        "SetUriScript" => {
            let uri = arg_str(args, 1, "string")?;
            let source = arg_str(args, 2, "string")?;
            state(lua)?.editor.uris.insert(uri, source);
            Ok(MultiValue::new())
        }
        "ClearUriScript" => {
            let uri = arg_str(args, 1, "string")?;
            state(lua)?.editor.uris.remove(&uri);
            Ok(MultiValue::new())
        }
        "ForceReloadSource" => {
            let uri = arg_str(args, 1, "string")?;
            let newsrc = arg_str(args, 2, "string")?;
            let targets: Vec<Ref> = {
                let mut st = state(lua)?;
                st.editor.uris.insert(uri.clone(), newsrc.clone());
                st.editor
                    .doc_uri
                    .iter()
                    .filter(|(_, u)| *u == &uri)
                    .map(|(d, _)| *d)
                    .collect()
            };
            for doc in targets {
                set_doc_text(lua, doc, &newsrc)?;
                doc_changed(lua, doc, &newsrc)?;
            }
            Ok(MultiValue::new())
        }
        "StripComments" => {
            let code = arg_str(args, 1, "string")?;
            ok(s(lua, &strip_comments(&code))?)
        }
        "EditSourceAsyncWithRanges" => {
            let script = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            let new_text = arg_str(args, 2, "string")?;
            let old = {
                let w = world(lua)?;
                match w.d().prop(script, "Source") {
                    Some(Variant::String(s)) => s.to_string(),
                    _ => String::new(),
                }
            };
            let updated = replace_range(&old, int_arg(args, 3), int_arg(args, 4), int_arg(args, 5), int_arg(args, 6), &new_text);
            {
                let mut w = world(lua)?;
                let d = w.dm();
                d.set_prop_live(script, rbx_dom_weak::ustr("Source"), Variant::String(updated.clone().into()));
            }
            ok(s(lua, &updated)?)
        }
        "RegisterAutocompleteCallback" | "RegisterScriptAnalysisCallback" => {
            let cname = arg_str(args, 1, "string")?;
            let cb = arg(args, 3);
            let mut st = state(lua)?;
            if name.starts_with("RegisterAuto") {
                st.editor.autocomplete.insert(cname, cb);
            } else {
                st.editor.analysis.insert(cname, cb);
            }
            Ok(MultiValue::new())
        }
        "DeregisterAutocompleteCallback" | "DeregisterScriptAnalysisCallback" => {
            let cname = arg_str(args, 1, "string")?;
            let mut st = state(lua)?;
            if name.starts_with("DeregisterAuto") {
                st.editor.autocomplete.remove(&cname);
            } else {
                st.editor.analysis.remove(&cname);
            }
            Ok(MultiValue::new())
        }
        "IsAutocompleteCallbackRegistered" | "IsScriptAnalysisCallbackRegistered" => {
            let cname = arg_str(args, 1, "string")?;
            let st = state(lua)?;
            let has = if name.starts_with("IsAuto") {
                st.editor.autocomplete.contains_key(&cname)
            } else {
                st.editor.analysis.contains_key(&cname)
            };
            ok(Value::Boolean(has))
        }
        _ => Err(rt_err(format!("{name} is not a valid member of ScriptEditorService"))),
    }
}

fn script_doc_call(lua: &Lua, name: &str, this: Ref, args: &MultiValue) -> mlua::Result<MultiValue> {
    security::check_method_identity(lua, "ScriptDocument", name)?;
    match name {
        "GetText" => {
            let text = doc_text(lua, this)?;
            if matches!(arg(args, 1), Value::Nil) {
                return ok(s(lua, &text)?);
            }
            let sl = int_arg(args, 1);
            let sc = if matches!(arg(args, 2), Value::Nil) { 0 } else { int_arg(args, 2) };
            let starts = line_starts(&text);
            let last = starts.len() as i64 - 1;
            let el = if matches!(arg(args, 3), Value::Nil) { last } else { int_arg(args, 3) };
            let ec = if matches!(arg(args, 4), Value::Nil) { i64::MAX } else { int_arg(args, 4) };
            let a = pos_to_offset(&text, sl, sc);
            let b = pos_to_offset(&text, el, ec);
            ok(s(lua, &text[a.min(b)..a.max(b)])?)
        }
        "GetLine" => {
            let line = if matches!(arg(args, 1), Value::Nil) { 0 } else { int_arg(args, 1) };
            ok(s(lua, &get_line_text(&doc_text(lua, this)?, line))?)
        }
        "GetLineCount" => ok(Value::Integer(line_starts(&doc_text(lua, this)?).len() as i64)),
        "GetScript" => {
            let kind = state(lua)?.editor.kind.get(&this).copied();
            match kind.and_then(backing_of) {
                Some((script, _)) => ok(inst_value(lua, script)?),
                None => ok(Value::Nil),
            }
        }
        "GetSelection" => {
            let (cl, cc, al, ac) = state(lua)?.editor.sel.get(&this).copied().unwrap_or((0, 0, 0, 0));
            Ok(MultiValue::from_iter([
                Value::Integer(cl),
                Value::Integer(cc),
                Value::Integer(al),
                Value::Integer(ac),
            ]))
        }
        "GetSelectionStart" | "GetSelectionEnd" => {
            let (cl, cc, al, ac) = state(lua)?.editor.sel.get(&this).copied().unwrap_or((0, 0, 0, 0));
            let (mut l, mut c) = (cl, cc);
            if (al, ac) < (cl, cc) {
                l = al;
                c = ac;
            }
            if name == "GetSelectionEnd" {
                l = if (al, ac) < (cl, cc) { cl } else { al };
                c = if (al, ac) < (cl, cc) { cc } else { ac };
            }
            Ok(MultiValue::from_iter([Value::Integer(l), Value::Integer(c)]))
        }
        "HasSelectedText" => {
            let (cl, cc, al, ac) = state(lua)?.editor.sel.get(&this).copied().unwrap_or((0, 0, 0, 0));
            ok(Value::Boolean((cl, cc) != (al, ac)))
        }
        "GetSelectedText" => {
            let (cl, cc, al, ac) = state(lua)?.editor.sel.get(&this).copied().unwrap_or((0, 0, 0, 0));
            let text = doc_text(lua, this)?;
            let a = pos_to_offset(&text, cl, cc);
            let b = pos_to_offset(&text, al, ac);
            ok(s(lua, &text[a.min(b)..a.max(b)])?)
        }
        "IsReadOnly" => ok(Value::Boolean(!state(lua)?.editor.reasons.get(&this).is_none_or(|r| r.is_empty()))),
        "GetReadOnlyReasons" => {
            let reasons = state(lua)?.editor.reasons.get(&this).cloned().unwrap_or_default();
            let t = lua.create_table()?;
            for (i, r) in reasons.iter().enumerate() {
                t.raw_set(i + 1, s(lua, r)?)?;
            }
            ok(Value::Table(t))
        }
        "AddReadOnlyReasonsAsync" | "RemoveReadOnlyReasonsAsync" => {
            let mut incoming: Vec<String> = Vec::new();
            if let Value::Table(t) = arg(args, 1) {
                for i in 1..=t.raw_len() {
                    if let Ok(Value::String(v)) = t.raw_get::<Value>(i) {
                        if let Ok(v) = v.to_str() {
                            incoming.push(v.to_string());
                        }
                    }
                }
            }
            let mut st = state(lua)?;
            let entry = st.editor.reasons.entry(this).or_default();
            if name.starts_with("Add") {
                for r in incoming {
                    if !entry.contains(&r) {
                        entry.push(r);
                    }
                }
            } else {
                entry.retain(|r| !incoming.contains(r));
            }
            Ok(MultiValue::new())
        }
        "ForceSetSelectionAsync" | "RequestSetSelectionAsync" => {
            let cl = int_arg(args, 1);
            let cc = int_arg(args, 2);
            let al = if matches!(arg(args, 3), Value::Nil) { cl } else { int_arg(args, 3) };
            let ac = if matches!(arg(args, 4), Value::Nil) { cc } else { int_arg(args, 4) };
            state(lua)?.editor.sel.insert(this, (cl, cc, al, ac));
            world(lua)?.fire(
                this,
                "SelectionChanged",
                vec![Value::Integer(cl), Value::Integer(cc), Value::Integer(al), Value::Integer(ac)],
            );
            Ok(MultiValue::new())
        }
        "EditTextAsync" => {
            let new_text = arg_str(args, 1, "string")?;
            let text = doc_text(lua, this)?;
            let updated = replace_range(&text, int_arg(args, 2), int_arg(args, 3), int_arg(args, 4), int_arg(args, 5), &new_text);
            set_doc_text(lua, this, &updated)?;
            doc_changed(lua, this, &updated)?;
            Ok(MultiValue::new())
        }
        "MultiEditTextAsync" | "ReviewableTextEditsAsync" => {
            apply_edits(lua, this, &arg(args, 1))?;
            Ok(MultiValue::new())
        }
        "CloseAsync" => {
            let svc = {
                let mut st = state(lua)?;
                let svc = st.editor.service;
                st.editor.docs.retain(|d| *d != this);
                st.editor.kind.remove(&this);
                st.editor.buffers.remove(&this);
                st.editor.sel.remove(&this);
                st.editor.reasons.remove(&this);
                st.editor.doc_uri.remove(&this);
                st.editor.command_bar.remove(&this);
                if st.editor.active == Some(this) {
                    st.editor.active = None;
                }
                svc
            };
            if let Some(svc) = svc {
                if !svc.is_none() {
                    let v = inst_value(lua, this)?;
                    world(lua)?.fire(svc, "TextDocumentDidClose", vec![v]);
                }
            }
            Ok(MultiValue::new())
        }
        "IsCommandBar" => ok(Value::Boolean(state(lua)?.editor.command_bar.contains(&this))),
        "GetInternalUri" => {
            let uri = state(lua)?.editor.doc_uri.get(&this).cloned().unwrap_or_default();
            ok(s(lua, &uri)?)
        }
        "GetViewport" => Ok(MultiValue::from_iter([Value::Integer(0), Value::Integer(0)])),
        _ => Err(rt_err(format!("{name} is not a valid member of ScriptDocument"))),
    }
}

fn selection_call(lua: &Lua, name: &str, this: Ref, args: &MultiValue) -> mlua::Result<MultiValue> {
    security::check_method_identity(lua, "Selection", name)?;
    let parse = |args: &MultiValue| -> mlua::Result<Vec<Ref>> {
        match arg(args, 1) {
            Value::Table(t) => {
                let mut v = Vec::new();
                for i in 1..=t.raw_len() {
                    if let Ok(val) = t.raw_get::<Value>(i) {
                        if let Some(r) = opt_inst(&val) {
                            v.push(r);
                        }
                    }
                }
                Ok(v)
            }
            _ => Err(rt_err("Argument 1 missing or nil")),
        }
    };
    match name {
        "Get" => {
            let sel = state(lua)?.selection.clone();
            let t = lua.create_table()?;
            for (i, r) in sel.iter().enumerate() {
                t.raw_set(i + 1, inst_value(lua, *r)?)?;
            }
            ok(Value::Table(t))
        }
        "Set" | "Add" | "Remove" => {
            let list = parse(args)?;
            {
                let mut st = state(lua)?;
                match name {
                    "Set" => st.selection = list,
                    "Add" => {
                        for r in list {
                            if !st.selection.contains(&r) {
                                st.selection.push(r);
                            }
                        }
                    }
                    _ => st.selection.retain(|r| !list.contains(r)),
                }
            }
            world(lua)?.fire(this, "SelectionChanged", vec![]);
            Ok(MultiValue::new())
        }
        "AddFocusCallback" => {
            state(lua)?.focus_callbacks.push(arg(args, 2));
            ok(Value::Nil)
        }
        // ClearTerrainSelectionHack / SetTerrainSelectionHack: the editor's
        // terrain selection, which a headless VM has no handle on.
        _ => Ok(MultiValue::new()),
    }
}

// ------------------------------------------------- VirtualInputManager /
// VirtualUser. Synthetic input: gated first (RobloxScript / LocalUser in
// the dump), then the mouse position / button state the real cursor
// maintains (World.input + the GUI share queues the Luau input step
// drains). Firing GuiButton.Activated / UIS InputBegan for synthetic
// events is the player crate's GuiEvent path (egui hit-testing), so
// those stay unwired here; keyboard events have no engine queue.
fn virt_num(args: &MultiValue, i: usize) -> f64 {
    match arg(args, i) {
        Value::Integer(n) => n as f64,
        Value::Number(n) => n,
        _ => 0.0,
    }
}

fn virt_vec2(args: &MultiValue, i: usize) -> Option<(f32, f32)> {
    match arg(args, i) {
        v @ Value::UserData(_) => opt_ud::<crate::ltypes::LVector2>(&v).map(|v| (v.0.x, v.0.y)),
        _ => None,
    }
}

fn virt_edge(button: u8, down: bool) {
    let mut sh = crate::gui::share();
    if (1..=3).contains(&button) {
        sh.buttons[(button - 1) as usize] = down;
    }
    sh.mouse_edges.push((button, down, false));
    if sh.mouse_edges.len() > 64 {
        sh.mouse_edges.remove(0);
    }
}

fn virtual_input_call(lua: &Lua, name: &str, owner: &str, _this: Ref, args: &MultiValue) -> mlua::Result<MultiValue> {
    security::check_method_identity(lua, owner, name)?;
    let set_xy = |lua: &Lua, x: f32, y: f32| {
        if let Ok(mut w) = world(lua) {
            w.input.mouse_xy = [x, y];
        }
    };
    match (owner, name) {
        ("VirtualInputManager", "SendMouseMoveEvent") => {
            set_xy(lua, virt_num(args, 1) as f32, virt_num(args, 2) as f32);
        }
        ("VirtualInputManager", "SendMouseMoveDeltaEvent") => {
            let cur = world(lua).map(|w| w.input.mouse_xy).unwrap_or([0.0, 0.0]);
            set_xy(lua, cur[0] + virt_num(args, 1) as f32, cur[1] + virt_num(args, 2) as f32);
        }
        ("VirtualInputManager", "SendMouseButtonEvent") => {
            set_xy(lua, virt_num(args, 1) as f32, virt_num(args, 2) as f32);
            // VIM's mouseButton is 0-based (0 left, 1 right, 2 middle);
            // the GUI share's buttons are 1-based.
            let button = match virt_num(args, 3) as i64 {
                0 => 1,
                1 => 2,
                2 => 3,
                n => (n.max(1).min(3)) as u8,
            };
            let down = matches!(arg(args, 4), Value::Boolean(true));
            virt_edge(button, down);
        }
        ("VirtualUser", "MoveMouse") => {
            if let Some((x, y)) = virt_vec2(args, 1) {
                set_xy(lua, x, y);
            }
        }
        ("VirtualUser", "Button1Down" | "Button2Down" | "Button1Up" | "Button2Up") => {
            if let Some((x, y)) = virt_vec2(args, 1) {
                set_xy(lua, x, y);
            }
            let button = if name.ends_with("Button2Down") || name.ends_with("Button2Up") { 2 } else { 1 };
            virt_edge(button, name.ends_with("Down"));
        }
        ("VirtualUser", "ClickButton1" | "ClickButton2") => {
            if let Some((x, y)) = virt_vec2(args, 1) {
                set_xy(lua, x, y);
            }
            let button = if name == "ClickButton2" { 2 } else { 1 };
            virt_edge(button, true);
            virt_edge(button, false);
        }
        ("VirtualUser", "TypeKey") => {
            let key = arg_str(args, 1, "string")?;
            // A press-and-release into the focused TextBox (the path the
            // soft keyboard's edits take); named keys do nothing here.
            if key.chars().count() == 1 {
                let focused = crate::gui::share().focus;
                if let Some(r) = focused.filter(|r| !r.is_none()) {
                    let is_box = {
                        let w = world(lua)?;
                        w.d().class_of(r).is_some_and(|c| doc::is_a(&c.to_string(), "TextBox"))
                    };
                    if is_box {
                        let (text, cur) = {
                            let w = world(lua)?;
                            let d = w.d();
                            let text = match d.prop(r, "Text") {
                                Some(Variant::String(s)) => s.to_string(),
                                _ => String::new(),
                            };
                            let cur = match d.prop(r, "CursorPosition") {
                                Some(Variant::Int32(n)) => n as i64,
                                Some(Variant::Int64(n)) => n,
                                Some(Variant::Float64(n)) => n as i64,
                                _ => 1,
                            };
                            (text, cur)
                        };
                        let mut at = (cur - 1).max(0) as usize;
                        if at > text.len() {
                            at = text.len();
                        }
                        while at < text.len() && !text.is_char_boundary(at) {
                            at += 1;
                        }
                        let mut new_text = String::with_capacity(text.len() + key.len());
                        new_text.push_str(&text[..at]);
                        new_text.push_str(&key);
                        new_text.push_str(&text[at..]);
                        let new_cur = (at + key.len() + 1) as i32;
                        super::gui_input::apply_textbox_edit(lua, r, Some(new_text), Some(new_cur), Some(new_cur));
                    }
                }
            }
        }
        ("VirtualUser", "StopRecording") => return ok(s(lua, "")?),
        _ => {}
    }
    Ok(MultiValue::new())
}


pub(crate) fn gated_inert_call(lua: &Lua, owner: &str, name: &str) -> mlua::Result<MultiValue> {
    let row = gated::GATED_INERT.iter().find(|(c, m, _, _)| *c == owner && *m == name).unwrap();
    if security::rule(owner, name).is_some() {
        security::check_method_identity(lua, owner, name)?;
    } else if !row.2.is_empty() {
        security::check_security_tag(lua, "call", name, row.2)?;
    }
    match row.3 {
        "s" => ok(s(lua, "")?),
        "b" => ok(Value::Boolean(false)),
        "i" => ok(Value::Integer(0)),
        "f" => ok(Value::Number(0.0)),
        "t" => ok(Value::Table(lua.create_table()?)),
        "n" => ok(Value::Nil),
        _ => Ok(MultiValue::new()),
    }
}

fn call_inner(lua: &Lua, name: &str, owner: &str, class: &str, this: Ref, args: &MultiValue) -> mlua::Result<MultiValue> {
    let me = arg(args, 0);
    match (owner, name) {
        // ---------------------------------------------------- Instance
        ("Instance", "GetDebugId") => {
            security::check_method_identity(lua, "Instance", "GetDebugId")?;
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            format!("{this:?}").hash(&mut h);
            ok(s(lua, &format!("{:016x}", h.finish()))?)
        }
        ("Instance", _) => lcall(lua, name, args.clone()),

        // ---------------------------------------------------- DataModel
        ("DataModel", "GetMessage") => ok(s(lua, "")?),
        ("DataModel", "GetRemoteBuildMode") => ok(Value::Boolean(false)),
        ("DataModel", "IsGearTypeAllowed") => {
            enum_arg(args, 1, "GearType")?;
            ok(Value::Boolean(false))
        }
        // We do not yet read or apply the platform's theme. Returning false
        // selects the app's own theme instead of pretending that it is synced.
        ("SystemThemeService", "isSystemThemeAvailable") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Boolean(false))
        }
        ("SystemThemeService", "getSystemTheme" | "getSystemThemeAsync") => {
            security::check_method_identity(lua, owner, name)?;
            // There is no native theme provider. Return the API's error enum,
            // not a fabricated light/dark preference. The async fallback has
            // no OS work to wait for and resolves immediately.
            ok(enum_val(lua, "SystemThemeValue", 0)?)
        }
        ("SystemThemeService", "setTheme") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "SystemThemeValue")?;
            // Accepted for API compatibility, but no native theme is applied.
            Ok(MultiValue::new())
        }
        ("SystemThemeService", "setClassicThemeActive") => {
            security::check_method_identity(lua, owner, name)?;
            if !matches!(arg(args, 1), Value::Boolean(_)) {
                return Err(rt_err("Argument 1 must be a boolean"));
            }
            Ok(MultiValue::new())
        }
        ("SystemThemeService", "setAppIcon") => {
            security::check_method_identity(lua, owner, name)?;
            // The mobile launcher icon cannot be changed here. Validate the
            // argument but do not claim that an icon change was applied.
            arg_str(args, 1, "string")?;
            Ok(MultiValue::new())
        }
        ("ScriptContext", "CompressLuaApp" | "ReportLuaRequireCount" | "EnableCoverage") => {
            security::check_method_identity(lua, owner, name)?;
            Ok(MultiValue::new())
        }
        ("ScriptContext", "GetLuauHeapInstanceReferenceReport" | "GetLuauHeapMemoryReport" | "GetCoverageStats") => {
            security::check_method_identity(lua, owner, name)?;
            if name != "GetCoverageStats" {
                let _ = arg_str(args, 1, "string")?;
            }
            ok(Value::Table(lua.create_table()?))
        }
        ("DataModel", "DefineFastFlag" | "DefineFastInt" | "DefineFastString" | "GetFastFlag" | "GetFastInt" | "GetFastString" | "GetEngineFeature" | "SetFlagVersion" | "GetPlaySessionId")
        | ("ScriptContext", "AddCoreScriptLocal")
        | ("InsertService", "LoadLocalAsset" | "GetLocalFileContents")
        | ("UserInputService", "GetPlatform")
        | ("GuiService", "GetNotificationTypeList" | "GetUIScaleOptions")
        | ("StarterGui", "RegisterSetCore" | "RegisterGetCore")
        | ("RunService", "GetRobloxVersion" | "GetCoreScriptVersion" | "SetRobloxGuiFocused" | "GetRobloxGuiFocused")
        | ("MessageBusService" | "MessageBusConnection" | "LocalStorageService" | "CookiesService"
            | "IXPService" | "MemStorageService" | "MemStorageConnection"
            | "RbxAnalyticsService" | "SessionService" | "ExperienceService" | "AppUpdateService"
            | "PolicyService" | "SafetyService" | "PermissionsService"
            | "ThirdPartyUserService" | "NotificationService" | "AdService"
            | "AchievementService" | "Animator" | "CaptureService" | "HttpRequest"
            | "AvatarEditorService" | "GenericChallengeService" | "AvatarChatService"
            | "VideoCaptureService" | "CoreGui" | "EventIngestService" | "SocialService"
            | "GroupService" | "AvatarCreationService" | "MarketplaceService"
            | "PlayerScripts" | "TelemetryService" | "AudioFocusService" | "SoundService"
            | "MaterialService" | "ScriptProfilerService", _) => core_members::call(lua, owner, name, args),
        ("DataModel", "OpenScreenshotsFolder")
        | ("RenderSettings", "GetMaxQualityLevel")
        | ("HttpService", "RequestInternal" | "GetHttpEnabled" | "SetHttpEnabled" | "GetUserAgent" | "JSONDecodeAsync" | "JSONEncodeAsync")
        | ("HttpRbxApiService", "GetDocumentationUrl")
        | ("TextService", "GetTextSize" | "GetTextBoundsAsync" | "GetTextSizeOffsetAsync" | "GetFamilyInfoAsync" | "GetFontMemoryData" | "SetResolutionScale") => {
            core_members::call(lua, owner, name, args)
        }
        ("UserGameSettings", "GetDefaultFramerateCap" | "GetTutorialState" | "ResetOnboardingCompleted" | "SetTutorialState") => {
            core_members::call(lua, owner, name, args)
        }

        // ---------------------------------------------------- RunService
        ("RunService", "BindToSimulation" | "BindToAnimation") => lcall(lua, name, args.clone()),
        ("RunService", "GetPredictionStatus") => {
            // Nothing is predicted: the server is authoritative over all of
            // its instances; a client predicts nothing either (Studio's edit
            // DataModel answers None).
            let v = if world(lua)?.side == Side::Server { 0 } else { 2 };
            ok(enum_val(lua, "PredictionStatus", v)?)
        }
        ("RunService", "IsResimulating") => ok(Value::Boolean(false)),
        ("RunService", "IsTeamCreateViewer") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Boolean(false))
        }
        ("RunService", "GetRobloxClientIxpEnrolledExperiments") => {
            security::check_method_identity(lua, owner, name)?;
            ok(s(lua, "")?)
        }
        ("RunService", "SetPredictionMode") => {
            if opt_inst(&arg(args, 1)).is_none() {
                return Err(rt_err("Argument 1 missing or nil"));
            }
            enum_arg(args, 2, "PredictionMode")?;
            nothing()
        }

        // ---------------------------------------------------- LogService / Logger
        ("LogService", "GetLogHistory") => {
            capture_output(lua)?;
            let entries = state(lua)?.history.clone();
            let t = lua.create_table_with_capacity(entries.len(), 0)?;
            for (i, (msg, ty, at)) in entries.into_iter().enumerate() {
                let e = lua.create_table()?;
                e.set("message", msg)?;
                e.set("messageType", enum_val(lua, "MessageType", ty)?)?;
                e.set("timestamp", at)?;
                t.set(i + 1, e)?;
            }
            ok(Value::Table(t))
        }
        ("LogService", "ClearOutput") => {
            // Studio clears its Output window; the session's history stays.
            nothing()
        }
        ("LogService", "GetHttpResultHistory") => ok(Value::Table(lua.create_table()?)),
        ("LogService", "RequestHttpResultApproved") => {
            world(lua)?.fire(this, "OnHttpResultApproved", vec![Value::Boolean(true)]);
            nothing()
        }
        ("LogService", "RequestServerOutput" | "RequestServerHttpResult") => nothing(),
        ("LogService", "ExecuteScript") => {
            if let Ok(code) = arg_str(args, 1, "string") {
                if !code.trim().is_empty() {
                    let _ = lua.load(&code).set_name("=DevConsoleCommand").exec();
                }
            }
            nothing()
        }
        ("ClientReplicator", "RequestServerStats") => nothing(),
        ("LogService" | "Logger", "GetLogger") => lcall(lua, "GetLogger", args.clone()),
        ("LogService" | "Logger", "Info" | "Warn" | "Output" | "Log") => {
            let mut a = MultiValue::new();
            a.push_back(me);
            a.push_back(s(lua, name)?);
            a.extend(rest(args));
            lcall(lua, "log", a)
        }

        // ---------------------------------------------------- ScriptContext
        ("ScriptContext", "SetTimeout") => {
            security::check_method_identity(lua, owner, name)?;
            let secs = match arg(args, 1) {
                Value::Integer(n) => n as f64,
                Value::Number(n) => n,
                _ => return Err(rt_err("Argument 1 missing or nil")),
            };
            crate::runtime::set_script_timeout(lua, secs);
            Ok(MultiValue::new())
        }
        ("ScriptContext", _) => Err(capability("call", name, "PluginOrOpenCloud")),

        // ---------------------------------------------------- Stats
        ("Stats", "GetBrowserTrackerId") => ok(s(lua, "0")?),
        ("Stats", "GetMemoryUsageMbForTag") => {
            let tag = enum_arg(args, 1, "DeveloperMemoryTag")?;
            let lua_mb = lua.used_memory() as f64 / (1024.0 * 1024.0);
            ok(Value::Number(match tag {
                0 => (rss_mb() - lua_mb).max(0.0),
                4 => lua_mb,
                _ => 0.0,
            }))
        }
        ("Stats", "GetTotalMemoryUsageMb") => ok(Value::Number(rss_mb())),
        ("Stats", _) => Err(capability("call", name, "InternalTest")),
        ("StatsItem", "GetValue" | "GetValueString") => {
            let item_name = world(lua)?
                .d()
                .dom
                .get_by_ref(this)
                .map(|i| i.name.clone())
                .unwrap_or_default();
            let ft = state(lua)?.frame_time * 1000.0;
            let val = match item_name.as_str() {
                "Memory" => rss_mb(),
                "CPU" => if ft > 0.0 { ft } else { 16.6 },
                "GPU" => if ft > 0.0 { (ft * 0.6).max(0.5) } else { 8.0 },
                "NetworkSent" | "NetworkReceived" => 0.0,
                "Ping" => 1.0,
                "MaxMemory" => 1024.0,
                "MaxCPU" | "MaxGPU" => 16.67,
                "MaxNetworkSent" | "MaxNetworkReceived" => 50.0,
                "MaxPing" => 100.0,
                _ => 0.0,
            };
            if name == "GetValueString" {
                ok(s(lua, format!("{val:.2}"))?)
            } else {
                ok(Value::Number(val))
            }
        }

        // ---------------------------------------------------- CollectionService
        ("CollectionService", "CreateCollection") => Err(rt_err("Collections are not enabled")),
        ("CollectionService", "GetCollection") => {
            arg_str(args, 1, "string")?;
            ok(Value::Table(lua.create_table()?))
        }
        ("CollectionService", "GetCollections") => {
            if opt_inst(&arg(args, 1)).is_none() {
                return Err(rt_err("Argument 1 missing or nil"));
            }
            ok(Value::Table(lua.create_table()?))
        }

        // ---------------------------------------------------- TweenService
        ("TweenService", "SmoothDamp") => lcall(lua, "SmoothDamp", args.clone()),

        // ---------------------------------------------------- HttpService
        ("HttpService", "GetSecret") => {
            arg_str(args, 1, "string")?;
            Err(rt_err("Can't find secret with given key"))
        }
        ("HttpService", "CreateWebStreamClient") => create_stream(lua, this, args),
        ("WebStreamClient" | "WebSocketClient", "Send") => {
            let data = match arg(args, 1) {
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v @ (Value::String(_) | Value::Integer(_) | Value::Number(_)) => match lua.coerce_string(v)? {
                    Some(d) => d.as_bytes().to_vec(),
                    None => return Err(rt_err("Argument 1 missing or nil")),
                },
                v => return Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
            };
            let (kind, id, st) = {
                let st = state(lua)?;
                let o = st.streams.0.get(&this).ok_or_else(|| rt_err(format!("{class} is not connected")))?;
                (o.kind, o.id, o.state)
            };
            // (Both wordings are rustudio's: Studio's are not measured.)
            if kind != stream::Kind::WebSocket {
                return Err(rt_err("Send is only supported for WebSocket clients"));
            }
            match id {
                Some(id) if st == 1 && stream::send(id, data) => nothing(),
                _ => Err(rt_err(format!("{class} is not connected"))),
            }
        }
        ("WebStreamClient" | "WebSocketClient", "Close") => {
            let mut st = state(lua)?;
            if let Some(o) = st.streams.0.get_mut(&this) {
                match o.id {
                    Some(id) if o.state <= 1 => stream::close(id, o.kind),
                    // Never connected (permission prompt still up): closed now.
                    None if o.state == 0 => {
                        o.waiting = None;
                        o.state = 3;
                        drop(st);
                        world(lua)?.fire(this, "Closed", vec![]);
                    }
                    _ => {}
                }
            }
            nothing()
        }

        // ---------------------------------------------------- EncodingService
        ("EncodingService", _) => encoding_call(lua, name, args),

        // ---------------------------------------------------- ReflectionService
        ("ReflectionService", "GetClass") => ok(reflect::get_class(lua, &arg_str(args, 1, "string")?, &arg(args, 2))?),
        ("ReflectionService", "GetClasses") => ok(reflect::get_classes(lua, &arg(args, 1))?),
        ("ReflectionService", _) => {
            let kind = match name {
                "GetPropertiesOfClass" => "Property",
                "GetMethodsOfClass" => "Function",
                _ => "Event",
            };
            ok(reflect::members_of(lua, &arg_str(args, 1, "string")?, kind, &arg(args, 2))?)
        }

        // ---------------------------------------------------- AnalyticsService
        ("AnalyticsService", "GetDurationLoggerTimestamp") => Err(capability("call", name, "InternalTest")),
        ("AnalyticsService", "FireEvent") => {
            arg_str(args, 1, "string")?;
            nothing()
        }
        ("AnalyticsService", _) => {
            // Every other call takes the player first: Studio logs (doesn't
            // throw) when it isn't one, and sends nothing in a Play test.
            impl_fn(lua, "analytics_player")?.call::<bool>(arg(args, 1))?;
            nothing()
        }

        // ---------------------------------------------------- CustomLog
        ("CustomLog", _) => Err(capability("call", name, "InternalTest")),

        // ---------------------------------------------------- CustomEvent
        ("CustomEvent", "GetAttachedReceivers") => {
            let list = receivers_of(lua, this)?;
            let t = lua.create_table()?;
            for (i, r) in list.into_iter().enumerate() {
                t.set(i + 1, inst_value(lua, r)?)?;
            }
            ok(Value::Table(t))
        }
        ("CustomEvent", "SetValue") => lcall(lua, "custom_event_set", args.clone()),
        ("CustomEventReceiver", "GetCurrentValue") => {
            let src = match world(lua)?.d().prop(this, "Source") {
                Some(Variant::Ref(r)) if !r.is_none() => Some(r),
                _ => None,
            };
            let src = match src {
                Some(r) => inst_value(lua, r)?,
                None => Value::Nil,
            };
            lcall(lua, "custom_event_value", src)
        }

        // ---------------------------------------------------- settings
        ("UserSettings", "IsUserFeatureEnabled") => {
            let f = arg_str(args, 1, "string")?;
            Err(rt_err(format!("Flag {f} does not exist")))
        }
        ("UserSettings", "Reset") => {
            emit(lua, rustudio_core::log::Level::Error, "Insufficient permissions to set ControlMode".into())?;
            Err(capability("set", "camera control mode", "RobloxScript"))
        }
        ("UserGameSettings", "GetCameraYInvertValue") => {
            let inv = matches!(ugs(lua)?.raw_get::<Value>("CameraYInverted")?, Value::Boolean(true));
            ok(Value::Integer(if inv { -1 } else { 1 }))
        }
        ("UserGameSettings", "GetOnboardingCompleted") => {
            arg_str(args, 1, "string")?;
            ok(Value::Boolean(false))
        }
        ("UserGameSettings", "SetOnboardingCompleted") => {
            arg_str(args, 1, "string")?;
            Err(rt_err("Invalid onboarding ID"))
        }
        ("UserGameSettings", "InFullScreen") => {
            let fs = matches!(ugs(lua)?.raw_get::<Value>("Fullscreen")?, Value::Boolean(true));
            ok(Value::Boolean(fs))
        }
        ("UserGameSettings", "InStudioMode") => ok(Value::Boolean(true)),
        ("UserGameSettings", _) => nothing(),
        ("GlobalSettings", _) => {
            let f = arg_str(args, 1, "string")?;
            if crate::runtime::security::current(lua) >= crate::runtime::security::CORE {
                return core_members::get_global_flag(lua, name, &f);
            }
            Err(rt_err(format!("Flag {f} does not exist")))
        }

        ("Object", "IsA") => {
            let c = arg_str(args, 1, "string")?;
            ok(Value::Boolean(rustudio_core::doc::is_a(class, &c)))
        }

        // ---------------------------------------------------- the rest
        ("ScriptService", "ResolveModulePath") => Err(rt_err("ScriptService:ResolveModulePath is not enabled")),
        ("UniqueIdLookupService", _) => Err(capability("call", name, "RemoteCommand")),
        // rustudio has no MicroProfiler: no captured data to hand out.
        ("MicroProfilerService", "GetDataSize") => ok(Value::Integer(0)),
        ("MicroProfilerService", _) => ok(Value::Integer(0)),
        ("RomarkService", _) => nothing(),
        ("GeneratedFolder", "SetPrimaryPart") => {
            let p = arg(args, 1);
            match opt_inst(&p) {
                Some(r) if rustudio_core::doc::is_a(&class_of(lua, r)?, "BasePart") => {
                    world(lua)?.dm().dom.get_by_ref_mut(this).map(|i| {
                        i.properties.insert("PrimaryPart".into(), Variant::Ref(r));
                    });
                    nothing()
                }
                _ => Err(rt_err("Argument 1 missing or nil")),
            }
        }
        ("ExplorerServiceVisibilityService", _) => {
            let r = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            ok(Value::Boolean(true))
        }
        // ------------------------------------------------ ChangeHistoryService
        ("ChangeHistoryService", "Undo" | "Redo") => {
            security::check_method_identity(lua, owner, name)?;
            {
                let mut w = world(lua)?;
                if name == "Undo" {
                    let _ = w.dm().undo();
                } else {
                    let _ = w.dm().redo();
                }
            }
            chs_pump(lua)?;
            Ok(MultiValue::new())
        }
        ("ChangeHistoryService", "GetCanUndo" | "GetCanRedo") => {
            security::check_method_identity(lua, owner, name)?;
            let v = {
                let w = world(lua)?;
                if name == "GetCanUndo" { w.d().chs_can_undo() } else { w.d().chs_can_redo() }
            };
            match v {
                Some(n) => Ok(MultiValue::from_iter([Value::Boolean(true), s(lua, &n)?])),
                None => Ok(MultiValue::from_iter([Value::Boolean(false), Value::Nil])),
            }
        }
        ("ChangeHistoryService", "SetWaypoint") => {
            security::check_method_identity(lua, owner, name)?;
            let n = arg_str(args, 1, "string")?;
            world(lua)?.dm().chs_set_waypoint(&n);
            Ok(MultiValue::new())
        }
        ("ChangeHistoryService", "ResetWaypoints") => {
            security::check_method_identity(lua, owner, name)?;
            world(lua)?.dm().chs_reset();
            Ok(MultiValue::new())
        }
        ("ChangeHistoryService", "SetEnabled") => {
            security::check_method_identity(lua, owner, name)?;
            let on = match arg(args, 1) {
                Value::Boolean(b) => b,
                _ => return Err(rt_err("Argument 1 must be a boolean")),
            };
            world(lua)?.dm().chs_set_enabled(on);
            Ok(MultiValue::new())
        }
        ("ChangeHistoryService", "IsRecordingInProgress") => {
            security::check_method_identity(lua, owner, name)?;
            let id = match arg(args, 1) {
                Value::String(v) => Some(v.to_str()?.to_string()),
                _ => None,
            };
            ok(Value::Boolean(world(lua)?.d().chs_recording_in_progress(id.as_deref())))
        }
        ("ChangeHistoryService", "TryBeginRecording") => {
            security::check_method_identity(lua, owner, name)?;
            let n = arg_str(args, 1, "string")?;
            let display = match arg(args, 2) {
                Value::String(v) => Some(v.to_str()?.to_string()),
                _ => None,
            };
            let id = world(lua)?.dm().chs_begin_recording(&n, display.as_deref());
            chs_pump(lua)?;
            match id {
                Some(id) => ok(s(lua, &id)?),
                None => ok(Value::Nil),
            }
        }
        ("ChangeHistoryService", "FinishRecording") => {
            security::check_method_identity(lua, owner, name)?;
            let id = arg_str(args, 1, "string")?;
            let op = match enum_arg(args, 2, "FinishRecordingOperation")? {
                0 => rustudio_core::doc::FinishOp::Cancel,
                1 => rustudio_core::doc::FinishOp::Commit,
                _ => rustudio_core::doc::FinishOp::Append,
            };
            if let Err(e) = world(lua)?.dm().chs_finish_recording(&id, op) {
                return Err(rt_err(e));
            }
            chs_pump(lua)?;
            Ok(MultiValue::new())
        }
        // ------------------------------------------------ VirtualInputManager / VirtualUser
        // Hidden input injection: every member is void in the dump and no
        // synthetic input is wired yet, so for the identities the dump's
        // gates admit (RobloxScript / LocalUser) these are inert no-ops.
        ("VirtualInputManager" | "VirtualUser", _) => virtual_input_call(lua, name, owner, this, args),
        ("ScriptEditorService", _) => editor_call(lua, name, this, args),
        ("ScriptDocument", _) => script_doc_call(lua, name, this, args),
        (
            "Selection",
            "Get" | "Set" | "Add" | "Remove" | "AddFocusCallback" | "ClearTerrainSelectionHack"
            | "SetTerrainSelectionHack",
        ) => selection_call(lua, name, this, args),
        // ------------------------------------------------ second hidden batch
        ("MeshContentProvider", "GetContentMemoryData") => {
            security::check_method_identity(lua, owner, name)?;
            // No mesh cache accounting offline: an empty report.
            ok(Value::Table(lua.create_table()?))
        }
        ("RibbonNotificationService", "OnNotificationUpdateFromPlugin") => {
            security::check_method_identity(lua, owner, name)?;
            let _ = arg_str(args, 1, "string")?;
            let _ = arg_str(args, 2, "string")?;
            Ok(MultiValue::new())
        }
        ("ToastNotificationService", "HideNotification" | "ShowNotification") => {
            security::check_method_identity(lua, owner, name)?;
            // Toasts are app-shell UI; there is no renderer in-game.
            let _ = arg_str(args, 1, "string")?;
            if name == "ShowNotification" {
                let _ = arg_str(args, 2, "string")?;
            }
            Ok(MultiValue::new())
        }
        ("NetworkServer", "EncryptStringForPlayerId") => {
            let plain = arg_str(args, 1, "string")?;
            let pid = match arg(args, 2) {
                Value::Integer(n) => n,
                Value::Number(n) => n as i64,
                _ => return Err(rt_err("Argument 2 missing or nil")),
            };
            // No per-player session key exists here: a deterministic
            // stand-in (playerId-keyed XOR, base64) for Studio's
            // server-side ciphertext.
            let key = pid.to_le_bytes();
            let enc: Vec<u8> = plain.bytes().enumerate().map(|(i, b)| b ^ key[i % 8]).collect();
            ok(s(lua, &encoding::base64_encode(&enc))?)
        }
        ("NetworkReplicator", "GetPlayer") => ok(Value::Nil),
        ("NetworkServer", _) => Err(capability("call", name, "RobloxScript")),
        // ---------------------------------------------------- AssetService /
        // MarketplaceService / GenerationService / WebSocketService
        ("AssetService", "DeserializeInstance") => {
            security::check_method_identity(lua, owner, name)?;
            let bytes = match arg(args, 1) {
                Value::String(s) => s.as_bytes().to_vec(),
                Value::Buffer(b) => b.to_vec(),
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
            };
            if !bytes.starts_with(b"<roblox!") {
                return Err(rt_err("Serializer::checkHeaderForXML can't read header"));
            }
            let dom = rbx_binary::from_reader(std::io::Cursor::new(bytes)).map_err(|e| rt_err(e.to_string()))?;
            let first = dom.root().children().first().copied().ok_or_else(|| rt_err("DeserializeInstance: no instances in string"))?;
            let made = {
                let mut w = world(lua)?;
                dom.clone_into_external(first, &mut w.dm().dom)
            };
            ok(inst_value(lua, made)?)
        }
        ("AssetService", "GetCreatorAssetID") => {
            match arg(args, 1) {
                Value::Integer(_) | Value::Number(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to int64", v.type_name()))),
            }
            // The creator lookup needs the asset backend; unknown reads 0.
            ok(Value::Integer(0))
        }
        ("AssetService", "GetOpaqueContentMetadataMap") => {
            security::check_method_identity(lua, owner, name)?;
            crate::runtime::editable::content_of(&arg(args, 1)).ok_or_else(|| rt_err("Unable to cast value to Content"))?;
            ok(Value::Table(lua.create_table()?))
        }
        ("MarketplaceService", "PromptBulkPurchase") => {
            security::check_method_identity(lua, owner, name)?;
            let player = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            {
                let w = world(lua)?;
                let is_player = w.d().dom.get_by_ref(player).is_some_and(|i| rustudio_core::doc::is_a(i.class.as_str(), "Player"));
                if !is_player { return Err(rt_err("Unable to cast value to Player")); }
            }
            match arg(args, 2) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
            }
            match arg(args, 3) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 3 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Dictionary", v.type_name()))),
            }
            // No bulk-purchase prompt surface or pricing backend exists in
            // this client: raise the requested event, then resolve the
            // flow as Aborted rather than leaving callers waiting forever.
            fire_sync(lua, this, "PromptBulkPurchaseRequested", vec![
                arg(args, 1).clone(),
                arg(args, 2).clone(),
                Value::Table(lua.create_table()?),
                Value::Integer(0),
                Value::Integer(0),
                arg(args, 3).clone(),
            ]);
            fire_sync(lua, this, "PromptBulkPurchaseFinished", vec![
                arg(args, 1).clone(),
                enum_val(lua, "MarketplaceBulkPurchasePromptStatus", 2)?,
                Value::Table(lua.create_table()?),
            ]);
            nothing()
        }
        ("GenerationService", "ExportMeshToGlbAsync") => {
            security::check_method_identity(lua, owner, name)?;
            let part = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            ok(glb::mesh_glb_bytes(lua, part)?)
        }
        ("GenerationService", "LoadModelFromGlbAsync") => {
            security::check_method_identity(lua, owner, name)?;
            let path = match arg(args, 1) {
                Value::String(s) => s.to_str()?.to_string(),
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
            };
            ok(glb::load_model_from_path(lua, &path)?)
        }
        ("WebSocketService", "CreateClient") => {
            let url = match arg(args, 1) {
                Value::String(s) => s.to_str()?.to_string(),
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
            };
            if !["ws://", "wss://", "http://", "https://"].iter().any(|p| url.starts_with(p)) {
                return Err(rt_err("URL must be http"));
            }
            // WebSocketService's own client, on the HttpService stream
            // machinery: no HttpEnabled or plugin gate (those belong to
            // HttpService's stream clients).
            let req = stream::Request { kind: stream::Kind::WebSocket, method: "GET".to_string(), url, headers: Vec::new(), body: None };
            let r = ext::create_any(lua, "WebSocketClient")?;
            if let Some(i) = world(lua)?.dm().dom.get_by_ref_mut(r) {
                i.name = "WebSocketClient".to_string();
            }
            let owner_ref = crate::runtime::running_script(lua);
            let id = stream::start(req, lua.app_data_ref::<egui::Context>().as_deref().cloned());
            state(lua)?.streams.0.insert(r, StreamObj { kind: stream::Kind::WebSocket, id: Some(id), state: 0, owner: owner_ref, waiting: None, ws: true });
            ok(inst_value(lua, r)?)
        }
        // ---------------------------------------------------- TeleportService
        // (internal RobloxScript plumbing around the teleport itself)
        ("TeleportService", "Block" | "TeleportCancel" | "TeleportReconnect") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("TeleportService", "TeleportTrustedBackForth" | "GetThirdPartyTeleportInfo") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::Boolean(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to bool", v.type_name()))),
            }
            Ok(MultiValue::new())
        }
        ("TeleportService", "TeleportTrustedBackHistory") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::Integer(_) | Value::Number(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to int64", v.type_name()))),
            }
            nothing()
        }
        ("TeleportService", "TeleportedPlacesBackHistory" | "TeleportedUniversesBackHistory") => {
            security::check_method_identity(lua, owner, name)?;
            // Rove teleports never record a back-history.
            ok(Value::Table(lua.create_table()?))
        }
        ("TeleportService", "PromptExperienceDetailsCompleted") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "PromptExperienceDetailsResult")?;
            match arg(args, 2) {
                Value::String(_) => {}
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
            }
            nothing()
        }
        ("TeleportService", "UnblockAsync") => {
            security::check_method_identity(lua, owner, name)?;
            Ok(MultiValue::new())
        }
        // ---------------------------------------------------- Workspace (internal)
        ("Workspace", "CalculateJumpHeight") => {
            security::check_method_identity(lua, owner, name)?;
            let g = float_arg(args, 1)?;
            let jp = float_arg(args, 2)?;
            // Takeoff velocity is JumpPower x 1.06 (the Humanoid's measured
            // factor); height is v^2 / 2g.
            let v = jp * 1.06;
            ok(Value::Number(v * v / (2.0 * g)))
        }
        ("Workspace", "CalculateJumpPower") => {
            security::check_method_identity(lua, owner, name)?;
            let g = float_arg(args, 1)?;
            let h = float_arg(args, 2)?;
            ok(Value::Number((2.0 * g * h).max(0.0).sqrt() / 1.06))
        }
        ("Workspace", "CalculateJumpDistance") => {
            security::check_method_identity(lua, owner, name)?;
            let g = float_arg(args, 1)?;
            let jp = float_arg(args, 2)?;
            let walk = float_arg(args, 3)?;
            let v = jp * 1.06;
            ok(Value::Number(walk * (2.0 * v / g)))
        }
        ("Workspace", "ExperimentalSolverIsEnabled") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Boolean(false))
        }
        ("Workspace", "SetPhysicsThrottleEnabled") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::Boolean(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to bool", v.type_name()))),
            }
            nothing()
        }
        ("Workspace", "ApplyRecommendedStreamingSettings") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Boolean(false))
        }
        ("Workspace", "ZoomToExtents") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("Workspace", "SetAvatarUnificationMode") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "AvatarUnificationMode")?;
            nothing()
        }
        ("Workspace", "SetMeshPartHeadsAndAccessories") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "MeshPartHeadsAndAccessories")?;
            nothing()
        }
        // ---------------------------------------------------- CommerceService / AdService
        ("CommerceService", "PromptCommerceProductPurchase") => {
            let player = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            {
                let w = world(lua)?;
                let is_player = w.d().dom.get_by_ref(player).is_some_and(|i| rustudio_core::doc::is_a(i.class.as_str(), "Player"));
                if !is_player { return Err(rt_err("Unable to cast value to Player")); }
            }
            match arg(args, 2) {
                Value::String(_) => {}
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
            }
            nothing()
        }
        ("CommerceService", "PrepareCommerceProductPurchase") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::String(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
            }
            ok(Value::Table(lua.create_table()?))
        }
        ("CommerceService", "SignalPromptCommerceProductPurchaseFinished") => {
            security::check_method_identity(lua, owner, name)?;
            let product_id = match arg(args, 1) {
                Value::String(s) => s.to_str()?.to_string(),
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
            };
            let did_try = match arg(args, 2) {
                Value::Boolean(b) => b,
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to bool", v.type_name()))),
            };
            match arg(args, 3) {
                Value::String(_) | Value::Nil => {}
                v => return Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
            }
            world(lua)?.fire(this, "PromptCommerceProductPurchaseFinished", vec![s(lua, &product_id)?, Value::Boolean(did_try)]);
            nothing()
        }
        ("AdService", "RegisterDisclosureButton") => {
            let button = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            {
                let w = world(lua)?;
                let is_button = w.d().dom.get_by_ref(button).is_some_and(|i| rustudio_core::doc::is_a(i.class.as_str(), "GuiButton"));
                if !is_button { return Err(rt_err("Unable to cast value to GuiButton")); }
            }
            match arg(args, 2) {
                Value::String(_) | Value::Nil => {}
                v => return Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
            }
            nothing()
        }
        // ---------------------------------------------------- GeometryService (internal)
        ("GeometryService", "HashMeshAsync") => {
            security::check_method_identity(lua, owner, name)?;
            let id = match arg(args, 1) {
                Value::String(s) => s.to_str()?.to_string(),
                v => crate::runtime::editable::content_of(&v)
                    .and_then(|c| c.as_uri().map(str::to_owned))
                    .ok_or_else(|| rt_err(format!("Unable to cast {} to ContentId", v.type_name())))?,
            };
            let bytes = rustudio_core::assets::generated(&id).map(|b| (*b).clone())
                .or_else(|| rustudio_core::assets::resolve(&id, None).and_then(|p| std::fs::read(p).ok()))
                .or_else(|| rustudio_core::assets::script_content_blocking(&id).ok().map(|b| (*b).clone()))
                .ok_or_else(|| rt_err("HashMeshAsync: could not load mesh content"))?;
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(&bytes);
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            ok(s(lua, &hex)?)
        }
        ("GeometryService", "TranscodeMesh") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            // The transcode pipeline (mesh optimization for upload) has no
            // counterpart here; the call is accepted.
            nothing()
        }
        ("GeometryService", "TranscodeModel") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            ok(Value::Table(lua.create_table()?))
        }
        // ---------------------------------------------------- RunService (internal)
        ("RunService", "GetControlAndVariantRolloutFlags") => {
            security::check_method_identity(lua, owner, name)?;
            // No experiment/control rollout is served to this client.
            Ok(MultiValue::new())
        }
        ("RunService", "GetPhysicsStepId") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Integer(0))
        }
        ("RunService", "GetRobloxClientChannel") => {
            security::check_method_identity(lua, owner, name)?;
            ok(s(lua, "LIVE")?)
        }
        ("RunService", "GetTotalScriptPlusExecutionTime") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Number(0.0))
        }
        ("RunService", "Pause" | "Run" | "Stop" | "Reset") => {
            // Studio play controls for plugins; a live client has no
            // separate play state to switch.
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("RunService", "Set3dRenderingEnabled") => {
            security::check_method_identity(lua, owner, name)?;
            bool_arg(args, 1)?;
            nothing()
        }
        ("RunService", "getThrottleFramerateEnabled") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Boolean(false))
        }
        ("RunService", "setThrottleFramerateEnabled") => {
            security::check_method_identity(lua, owner, name)?;
            bool_arg(args, 1)?;
            nothing()
        }
        // ---------------------------------------------------- ContentProvider (internal)
        ("ContentProvider", "GetDependencyContentIds") => {
            security::check_method_identity(lua, owner, name)?;
            let root = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            // Every distinct non-empty ContentId property in the subtree
            // (the dependencies a loader would preload for this root).
            let mut ids: Vec<String> = Vec::new();
            {
                let w = world(lua)?;
                let d = w.d();
                let mut props: Vec<Variant> = Vec::new();
                if let Some(inst) = d.dom.get_by_ref(root) {
                    props.extend(inst.properties.values().cloned());
                }
                for inst in d.dom.descendants_of(root) {
                    props.extend(inst.properties.values().cloned());
                }
                for v in &props {
                    if let Variant::ContentId(c) = v {
                        let cur = c.as_str();
                        if !cur.is_empty() && !ids.iter().any(|x| x == cur) {
                            ids.push(cur.to_string());
                        }
                    }
                }
            }
            let t = lua.create_table()?;
            for (ix, id) in ids.iter().enumerate() {
                t.set((ix + 1) as i64, s(lua, id)?)?;
            }
            ok(Value::Table(t))
        }
        ("ContentProvider", "GetFailedRequests" | "GetDetailedFailedRequests") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("ContentProvider", "SetBaseUrl") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            // The asset base URL is host-owned configuration; accepted
            // and left unchanged.
            nothing()
        }
        // ---------------------------------------------------- Players (LocalUser-internal)
        ("Players", "CreateLocalPlayer") => {
            security::check_method_identity(lua, owner, name)?;
            let lp = {
                let w = world(lua)?;
                match w.d().prop(this, "LocalPlayer") {
                    Some(Variant::Ref(p)) => Some(p),
                    _ => None,
                }
            };
            match lp {
                Some(p) => ok(inst_value(lua, p)?),
                None => ok(Value::Nil),
            }
        }
        ("Players", "CreateThumbnailPlayer") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Nil)
        }
        ("Players", "ResetLocalPlayer") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        // ---------------------------------------------------- UserInputService (internal)
        ("UserInputService", "GetDeviceLevel") => {
            security::check_method_identity(lua, owner, name)?;
            ok(enum_val(lua, "DeviceLevel", 1)?)
        }
        ("UserInputService", "GetDeviceType") => {
            security::check_method_identity(lua, owner, name)?;
            // Phone on Android, Desktop elsewhere (DeviceType).
            ok(enum_val(lua, "DeviceType", if cfg!(target_os = "android") { 3 } else { 1 })?)
        }
        ("UserInputService", "GetPasteText") => {
            security::check_method_identity(lua, owner, name)?;
            ok(s(lua, "")?)
        }
        ("UserInputService", "SendAppUISizes") => {
            security::check_method_identity(lua, owner, name)?;
            vec2_arg(args, 1)?;
            vec2_arg(args, 2)?;
            vec2_arg(args, 3)?;
            vec2_arg(args, 4)?;
            nothing()
        }
        // ---------------------------------------------------- SoundService (internal)
        ("SoundService", "BeginRecording") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Boolean(false))
        }
        ("SoundService", "EndRecording") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("SoundService", "InsertAsset") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::String(_) | Value::UserData(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to ContentId", v.type_name()))),
            }
            str_arg(args, 2)?;
            match arg(args, 3) {
                Value::Boolean(_) | Value::Nil => {}
                v => return Err(rt_err(format!("Unable to cast {} to bool", v.type_name()))),
            }
            // The insert-into-selection editor flow has no counterpart
            // here; no instances are produced.
            ok(Value::Table(lua.create_table()?))
        }
        ("SoundService", "OpenAttenuationCurveEditor" | "OpenDirectionalCurveEditor") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::Table(_) | Value::UserData(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Instances", v.type_name()))),
            }
            nothing()
        }
        // ---------------------------------------------------- HttpService (internal)
        ("HttpService", "CreateWebStreamClientInternal") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "WebStreamClientType")?;
            match arg(args, 2) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Dictionary", v.type_name()))),
            }
            ok(Value::Nil)
        }
        ("HttpService", "RequestAccessTokenScopesAsync") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
            }
            ok(Value::Nil)
        }
        // ---------------------------------------------------- PhysicsService (internal IK)
        ("PhysicsService", "IkSolve" | "LocalIkSolve") => {
            security::check_method_identity(lua, owner, name)?;
            let part = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            {
                let w = world(lua)?;
                let is_part = w.d().dom.get_by_ref(part).is_some_and(|i| rustudio_core::doc::is_a(i.class.as_str(), "BasePart"));
                if !is_part { return Err(rt_err("Unable to cast value to BasePart")); }
            }
            cframe_arg(args, 2)?;
            float_arg(args, 3)?;
            float_arg(args, 4)?;
            // No IK solver runs in this client; the call is validated
            // and accepted without moving the part.
            nothing()
        }
        // ---------------------------------------------------- TextChatService (universe chat)
        ("TextChatService", "SendUniverseChatMessageAsync") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            match arg(args, 2) {
                Value::String(_) | Value::Nil => {}
                v => return Err(rt_err(format!("Unable to cast {} to string", v.type_name()))),
            }
            ok(Value::Nil)
        }
        ("TextChatService", "SendUniverseChatPresetAsync" | "SendDictatedSpeechUniverseChatAsync") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            ok(Value::Nil)
        }
        // ---------------------------------------------------- GuiService (internal)
        ("GuiService", "GetClosestVisibleDialogToPosition") => {
            security::check_method_identity(lua, owner, name)?;
            vec3_arg(args, 1)?;
            ok(Value::Nil)
        }
        // ---------------------------------------------------- LocalizationService (Studio prompts)
        ("LocalizationService", "PromptDownloadGameTableToCSV") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            nothing()
        }
        ("LocalizationService", "PromptExportToCSVs" | "PromptImportFromCSVs") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("LocalizationService", "PromptUploadCSVToGameTable") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Nil)
        }
        // ---------------------------------------------------- ContextActionService (core-activate API)
        ("ContextActionService", "BindCoreActivate") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "UserInputType")?;
            match arg(args, 2) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
            }
            nothing()
        }
        ("ContextActionService", "UnbindCoreActivate") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "UserInputType")?;
            match arg(args, 2) {
                Value::Integer(_) | Value::Number(_) | Value::UserData(_) | Value::Nil => {}
                v => return Err(rt_err(format!("Unable to cast {} to KeyCode", v.type_name()))),
            }
            nothing()
        }
        ("ContextActionService", "GetInputContexts" | "GetInputSchemaKeyCodeTree") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Table(lua.create_table()?))
        }
        // ---------------------------------------------------- ScriptContext (internal reports)
        ("ScriptContext", "CompressLuaApp" | "ReportLuaRequireCount") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("ScriptContext", "GetLuauHeapInstanceReferenceReport" | "GetLuauHeapMemoryReport") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            ok(Value::Table(lua.create_table()?))
        }
        // ---------------------------------------------------- Stats (internal)
        ("Stats", "GetPaginatedMemoryByTexture") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "TextureQueryType")?;
            match arg(args, 2) {
                Value::Integer(_) | Value::Number(_) => {}
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to int", v.type_name()))),
            }
            match arg(args, 3) {
                Value::Integer(_) | Value::Number(_) => {}
                Value::Nil => return Err(rt_err("Argument 3 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to int", v.type_name()))),
            }
            ok(Value::Table(lua.create_table()?))
        }
        // ---------------------------------------------------- Debris / StarterPlayer / LanguageService
        ("Debris", "SetLegacyMaxItems") => {
            security::check_method_identity(lua, owner, name)?;
            bool_arg(args, 1)?;
            nothing()
        }
        ("StarterPlayer", "ClearDefaults") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("LanguageService", "GetCapabilitiesUsedInPackageAsync") => {
            match arg(args, 1) {
                Value::Table(_) | Value::UserData(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Instances", v.type_name()))),
            }
            ok(Value::Table(lua.create_table()?))
        }
        // ---------------------------------------------------- AdService (rewarded ads)
        ("AdService", "ShowRewardedVideoAdAtClientAsync") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            // No ad inventory in this client: the show never becomes
            // ready (ShowAdResult.AdNotReady).
            ok(enum_val(lua, "ShowAdResult", 2)?)
        }
        // ---------------------------------------------------- InsertService (internal variants)
        ("InsertService", "LoadAssetWithBytecodeAsync") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::String(_) | Value::Buffer(_) | Value::UserData(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Content", v.type_name()))),
            }
            ok(Value::Nil)
        }
        ("InsertService", "LoadAssetWithFormat") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            str_arg(args, 2)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("InsertService", "LoadPackageAssetAsync") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::String(_) | Value::UserData(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to ContentId", v.type_name()))),
            }
            ok(Value::Table(lua.create_table()?))
        }
        // ---------------------------------------------------- StudioService (plugin-facing)
        ("StudioService", "AnimationIdSelected") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            nothing()
        }
        ("StudioService", "CopyToClipboard") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            // No clipboard bridge in the client; the copy is accepted
            // and dropped.
            nothing()
        }
        ("StudioService", "GetBadgeConfigureUrl" | "GetBadgeUploadUrl" | "GetStartupAssetId" | "GetStartupPluginId" | "GetTermsOfUseUrl") => {
            security::check_method_identity(lua, owner, name)?;
            if name == "GetBadgeConfigureUrl" {
                int64_arg(args, 1)?;
            }
            ok(s(lua, "")?)
        }
        ("StudioService", "GetResourceByCategory") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("StudioService", "HasInternalPermission" | "IsPluginInstalled" | "IsPluginUpToDate") => {
            security::check_method_identity(lua, owner, name)?;
            if name != "HasInternalPermission" {
                int64_arg(args, 1)?;
            }
            if name == "IsPluginUpToDate" {
                int64_arg(args, 2)?;
            }
            ok(Value::Boolean(false))
        }
        ("StudioService", "OpenInBrowser_DONOTUSE") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            nothing()
        }
        ("StudioService", "SetPluginEnabled") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            bool_arg(args, 2)?;
            nothing()
        }
        ("StudioService", "ShowPublishToRoblox" | "UpdatePluginManagement") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("StudioService", "TryInstallPlugin") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            int64_arg(args, 2)?;
            nothing()
        }
        ("StudioService", "UninstallPlugin") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            nothing()
        }
        ("StudioService", "GizmoRaycast") => {
            security::check_method_identity(lua, owner, name)?;
            vec3_arg(args, 1)?;
            vec3_arg(args, 2)?;
            match arg(args, 3) {
                Value::UserData(_) => {}
                Value::Nil => return Err(rt_err("Argument 3 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to RaycastParams", v.type_name()))),
            }
            // No hit: the editor viewport raycast has no client result.
            ok(Value::Nil)
        }
        ("StudioService", "PromptImportFile" | "PromptImportFileAsync") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
            }
            ok(Value::Nil)
        }
        ("StudioService", "PromptImportFiles" | "PromptImportFilesAsync") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
            }
            ok(Value::Table(lua.create_table()?))
        }
        // ---------------------------------------------------- UGCValidationService
        // Computations run over the EditableMesh triangle soup the
        // validation plugins hand us; where a check has no counterpart
        // quantity here (cage relevancy tuples, FACS expressiveness),
        // the member validates its arguments and returns the inert
        // result, as noted per member.
        ("UGCValidationService", "CalculateAverageEditableCageMeshDistance") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, inner) = editable_mesh_arg(args, 1)?;
            let (_, outer) = editable_mesh_arg(args, 2)?;
            editable_mesh_arg(args, 3)?;
            let it = cframe_value(args, 4)?;
            let ot = cframe_value(args, 5)?;
            let inner_pts: Vec<glam::Vec3> = unique_positions(&inner).iter().map(|p| it.apply(*p)).collect();
            let outer_pts: Vec<glam::Vec3> = unique_positions(&outer).iter().map(|p| ot.apply(*p)).collect();
            if inner_pts.is_empty() || outer_pts.is_empty() {
                return ok(Value::Number(0.0));
            }
            let step = (outer_pts.len() / 512).max(1);
            let mut total = 0f32;
            for p in &inner_pts {
                let mut best = f32::MAX;
                let mut j = 0;
                while j < outer_pts.len() {
                    best = best.min(p.distance_squared(outer_pts[j]));
                    j += step;
                }
                total += best.sqrt();
            }
            let n = inner_pts.len().max(1) as f32;
            ok(Value::Number((total / n) as f64))
        }
        ("UGCValidationService", "CalculateBodyMaxCageDistance" | "CalculateEditableMeshModifiedCageBoundingBox" | "CalculateEditableMeshNumModifiedCageUVsInSet" | "GetEditableCagingRelevancyMetrics" | "ValidateEditableMeshCageMeshIntersection" | "ValidatePropertiesSensible") => {
            security::check_method_identity(lua, owner, name)?;
            match name {
                "CalculateBodyMaxCageDistance" => {
                    match arg(args, 1) {
                        Value::Table(_) => {}
                        Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                        v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
                    }
                }
                "CalculateEditableMeshModifiedCageBoundingBox" | "CalculateEditableMeshNumModifiedCageUVsInSet" => {
                    vec2_list(args, 1)?;
                    editable_mesh_arg(args, 2)?;
                    cframe_value(args, 3)?;
                    editable_mesh_arg(args, 4)?;
                    cframe_value(args, 5)?;
                }
                "GetEditableCagingRelevancyMetrics" => {
                    editable_mesh_arg(args, 1)?;
                    editable_mesh_arg(args, 2)?;
                    editable_mesh_arg(args, 3)?;
                    vec3_value(args, 4)?;
                    vec3_value(args, 5)?;
                }
                "ValidateEditableMeshCageMeshIntersection" => {
                    editable_mesh_arg(args, 1)?;
                    editable_mesh_arg(args, 2)?;
                    editable_mesh_arg(args, 3)?;
                }
                _ => {
                    opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
                    match arg(args, 2) {
                        Value::Table(_) => {}
                        Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                        v => return Err(rt_err(format!("Unable to cast {} to Dictionary", v.type_name()))),
                    }
                }
            }
            // Tuple results (modified-cage box/metrics, body cage
            // distance, sensible-properties report) have no producer
            // here; the calls validate and yield nothing.
            Ok(MultiValue::new())
        }
        ("UGCValidationService", "CalculateEditableMeshInsideMeshPercentage") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, root) = editable_mesh_arg(args, 1)?;
            let (_, query) = editable_mesh_arg(args, 2)?;
            let xf = cframe_value(args, 3)?;
            let scale = vec3_value(args, 4)?;
            // Estimate: containment is tested against the root mesh's
            // bounding box (the exact parity test stays native-side).
            let pts = unique_positions(&query);
            let mut inside = 0usize;
            for p in &pts {
                let q = xf.apply(*p) * scale;
                if (root.min.x..=root.max.x).contains(&q.x)
                    && (root.min.y..=root.max.y).contains(&q.y)
                    && (root.min.z..=root.max.z).contains(&q.z) {
                    inside += 1;
                }
            }
            let pct = if pts.is_empty() { 0.0 } else { inside as f32 / pts.len() as f32 };
            ok(Value::Number(pct as f64))
        }
        ("UGCValidationService", "CalculateEditableMeshTotalSurfaceArea") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let scale = vec3_value(args, 2)?;
            let mut area = 0f32;
            for tri in data.positions.chunks_exact(3) {
                let a = tri[0] * scale;
                let b = tri[1] * scale;
                let c = tri[2] * scale;
                area += (b - a).cross(c - a).length() * 0.5;
            }
            ok(Value::Number(area as f64))
        }
        ("UGCValidationService", "CalculateEditableMeshUniqueUVCount" | "GetEditableMeshTriCount") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let n = if name == "CalculateEditableMeshUniqueUVCount" {
                unique_uv_bits(&data).len()
            } else {
                data.positions.len() / 3
            };
            ok(Value::Integer(n as i64))
        }
        ("PlatformService", "Upper") => {
            // LuaApp's shell uppercases platform strings through here.
            let value = str_arg(args, 1)?;
            ok(s(lua, &value.to_uppercase())?)
        }
        ("PlatformService", "BeginPlatformStorePurchase") => {
            // The platform store is not this client's storefront; the
            // Marketplace prompts cover purchases. Validate and no-op.
            str_arg(args, 1)?;
            nothing()
        }
        ("AccountService", "MagicLogin") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            // The native client performs the magic login and hands the
            // session back; here the host (universal_app.rs) opens the
            // editor's sign-in when it sees the flag.
            state(lua)?.magic_login = true;
            nothing()
        }
        ("FriendsCallingService", "AnswerCall" | "ReceiveCall") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            nothing()
        }
        ("FriendsCallingService", "EndCall") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            str_arg(args, 2)?;
            nothing()
        }
        ("FriendsCallingService", "StartCall") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::Table(_) => {}
                v => return Err(rt_err(format!("Unable to cast {} to Dictionary", v.type_name()))),
            }
            nothing()
        }
        ("FriendsCallingService", "SetMuted") => {
            security::check_method_identity(lua, owner, name)?;
            bool_arg(args, 1)?;
            nothing()
        }
        ("FriendsCallingService", "SetVolume") => {
            security::check_method_identity(lua, owner, name)?;
            float_arg(args, 1)?;
            nothing()
        }
        ("UGCValidationService", "AreInstanceTreesEquivalent") => {
            security::check_method_identity(lua, owner, name)?;
            let a = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            let b = opt_inst(&arg(args, 2)).ok_or_else(|| rt_err("Argument 2 missing or nil"))?;
            let w = world(lua)?;
            let mut budget = 10_000usize;
            ok(Value::Boolean(trees_equivalent(w.d(), a, b, &mut budget)))
        }
        ("UGCValidationService", "CanLoadAsset") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            // No UGC asset backend to probe here.
            ok(Value::Boolean(false))
        }
        ("UGCValidationService", "CheckEditableMeshInCameraFrustum") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let scale = vec3_value(args, 2)?;
            let handle = cframe_value(args, 3)?;
            let camera = cframe_value(args, 4)?;
            // Estimate: the mesh bounds centre against a 70-degree
            // vertical-FOV frustum at 16:9.
            let centre = handle.apply(((data.min + data.max) * 0.5) * scale);
            let local = camera.inverse().apply(centre);
            let forward = -local.z;
            let tan_v = 35f32.to_radians().tan();
            let visible = forward > 0.0
                && local.x.abs() <= forward * tan_v * 1.7778
                && local.y.abs() <= forward * tan_v;
            ok(Value::Boolean(visible))
        }
        ("UGCValidationService", "CreateEditableImageFromBinaryStringRobloxOnly") => {
            security::check_method_identity(lua, owner, name)?;
            let bytes = binary_arg(args, 1)?;
            let d = rustudio_core::texture::decode(&bytes).map_err(|e| rt_err(e))?;
            ok(crate::runtime::editable::add_image_from_pixels(lua, d.width, d.height, d.pixels)?)
        }
        ("UGCValidationService", "CreateEditableImageOriginalSizeAsync") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            ok(Value::Nil)
        }
        ("UGCValidationService", "CreateEditableMeshFromBinaryStringRobloxOnly") => {
            security::check_method_identity(lua, owner, name)?;
            let bytes = binary_arg(args, 1)?;
            let data = rustudio_core::mesh::parse(&bytes).map_err(|e| rt_err(e))?;
            ok(crate::runtime::editable::add_mesh_from_data(lua, &data)?)
        }
        ("UGCValidationService", "DoesMeshHaveSkinningData" | "GetMeshDataBinaryString" | "GetMeshVerts") => {
            security::check_method_identity(lua, owner, name)?;
            let id = str_arg(args, 1)?;
            let bytes = rustudio_core::assets::generated(&id).map(|b| (*b).clone())
                .or_else(|| rustudio_core::assets::resolve(&id, None).and_then(|p| std::fs::read(p).ok()))
                .or_else(|| rustudio_core::assets::script_content_blocking(&id).ok().map(|b| (*b).clone()));
            match name {
                "DoesMeshHaveSkinningData" => {
                    let has = bytes.and_then(|b| rustudio_core::mesh::parse(&b).ok()).is_some_and(|d| d.skin.is_some());
                    ok(Value::Boolean(has))
                }
                "GetMeshDataBinaryString" => {
                    let bytes = bytes.ok_or_else(|| rt_err("GetMeshDataBinaryString: could not load mesh content"))?;
                    ok(s(lua, &bytes)?)
                }
                _ => {
                    let bytes = bytes.ok_or_else(|| rt_err("GetMeshVerts: could not load mesh content"))?;
                    let data = rustudio_core::mesh::parse(&bytes).map_err(|e| rt_err(e))?;
                    let pts = unique_positions(&data);
                    let t = lua.create_table()?;
                    for (ix, p) in pts.iter().enumerate() {
                        t.set((ix + 1) as i64, crate::ltypes::LVector3(*p).into_value())?;
                    }
                    ok(Value::Table(t))
                }
            }
        }
        ("UGCValidationService", "DoesSurfaceAppearanceMatchTexturePackAsync") => {
            security::check_method_identity(lua, owner, name)?;
            let sa = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            {
                let w = world(lua)?;
                let is_sa = w.d().dom.get_by_ref(sa).is_some_and(|i| rustudio_core::doc::is_a(i.class.as_str(), "SurfaceAppearance"));
                if !is_sa { return Err(rt_err("Unable to cast value to SurfaceAppearance")); }
            }
            ok(Value::Boolean(false))
        }
        ("UGCValidationService", "FetchAssetWithFormat") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::String(_) | Value::UserData(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to ContentId", v.type_name()))),
            }
            str_arg(args, 2)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("UGCValidationService", "GetBoundingBoxManipulationData") => {
            security::check_method_identity(lua, owner, name)?;
            for ix in 1..=3 {
                match arg(args, ix) {
                    Value::Table(_) => {}
                    Value::Nil => return Err(rt_err(format!("Argument {ix} missing or nil"))),
                    v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
                }
            }
            ok(Value::Nil)
        }
        ("UGCValidationService", "GetDynamicHeadEditableMeshInactiveControls") => {
            security::check_method_identity(lua, owner, name)?;
            editable_mesh_arg(args, 1)?;
            match arg(args, 2) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
            }
            Ok(MultiValue::new())
        }
        ("UGCValidationService", "GetEditableImageSize") => {
            security::check_method_identity(lua, owner, name)?;
            let r = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            let (w, h) = crate::runtime::editable::editable_image_size(r)
                .ok_or_else(|| rt_err("Unable to cast value to EditableImage"))?;
            ok(Value::UserData(lua.create_userdata(crate::ltypes::LVector2(glam::Vec2::new(w as f32, h as f32)))?))
        }
        ("UGCValidationService", "GetEditableMeshMaxNearbyVerticesCollisions") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let scale = vec3_value(args, 2)?;
            let pts: Vec<glam::Vec3> = unique_positions(&data).iter().map(|p| *p * scale).collect();
            let step = (pts.len() / 6000).max(1);
            let idx: Vec<usize> = (0..pts.len()).step_by(step).collect();
            let mut count = 0i64;
            for (a, &i) in idx.iter().enumerate() {
                for &j in &idx[a + 1..] {
                    if pts[i].distance_squared(pts[j]) < 1e-6 {
                        count += 1;
                    }
                }
            }
            ok(Value::Integer(count))
        }
        ("UGCValidationService", "GetEditableMeshSkinningTransferJointsInfo" | "GetMaximalJointDistancesWithinFacs") => {
            security::check_method_identity(lua, owner, name)?;
            editable_mesh_arg(args, 1)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("UGCValidationService", "GetEditableMeshVertColors") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let mut seen: Vec<glam::Vec3> = Vec::new();
            let t = lua.create_table()?;
            let mut ix = 0i64;
            for (p, c) in data.positions.iter().zip(&data.colors) {
                if !seen.contains(p) {
                    seen.push(*p);
                    ix += 1;
                    t.set(ix, Value::UserData(lua.create_userdata(crate::ltypes::LColor3([c.x, c.y, c.z]))?))?;
                }
            }
            ok(Value::Table(t))
        }
        ("UGCValidationService", "GetEditableMeshVerticesSimilarityRate") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            vec3_value(args, 2)?;
            // Estimate: the share of corners whose position is a distinct
            // vertex (1 = no duplicated positions at all).
            let rate = if data.positions.is_empty() {
                0.0
            } else {
                unique_positions(&data).len() as f32 / data.positions.len() as f32
            };
            ok(Value::Number(rate as f64))
        }
        ("UGCValidationService", "GetEditableMeshVerts") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let pts = unique_positions(&data);
            let t = lua.create_table()?;
            for (ix, p) in pts.iter().enumerate() {
                t.set((ix + 1) as i64, crate::ltypes::LVector3(*p).into_value())?;
            }
            ok(Value::Table(t))
        }
        ("UGCValidationService", "GetExpectedTposeRotation") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "RigLabel")?;
            opt_inst(&arg(args, 2)).ok_or_else(|| rt_err("Argument 2 missing or nil"))?;
            let xf = rustudio_core::math::Xform { pos: glam::Vec3::ZERO, rot: glam::Mat3::IDENTITY };
            ok(mlua::IntoLua::into_lua(crate::ltypes::LCFrame(xf), lua)?)
        }
        ("UGCValidationService", "GetFacsDrivenJointNamesFromEditableMesh" | "GetSkinnedJointNamesFromEditableMesh") => {
            security::check_method_identity(lua, owner, name)?;
            let (r, _) = editable_mesh_arg(args, 1)?;
            let names = crate::runtime::editable::editable_mesh_joint_names(r, name.starts_with("GetFacs"));
            let mut vals: Vec<Value> = Vec::new();
            for n in &names {
                vals.push(s(lua, n)?);
            }
            Ok(MultiValue::from_iter(vals))
        }
        ("UGCValidationService", "GetLayeredClothingPostDeformationSize") => {
            security::check_method_identity(lua, owner, name)?;
            let acc = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            {
                let w = world(lua)?;
                let is_acc = w.d().dom.get_by_ref(acc).is_some_and(|i| rustudio_core::doc::is_a(i.class.as_str(), "Accessory"));
                if !is_acc { return Err(rt_err("Unable to cast value to Accessory")); }
            }
            let (_, data) = editable_mesh_arg(args, 2)?;
            let scale = vec3_value(args, 3)?;
            let size = (data.max - data.min) * scale;
            ok(crate::ltypes::LVector3(size).into_value())
        }
        ("UGCValidationService", "GetMinAndMaxMeshSizeAcrossAllFacs") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let size = data.max - data.min;
            let t = lua.create_table()?;
            t.set(1i64, crate::ltypes::LVector3(size).into_value())?;
            t.set(2i64, crate::ltypes::LVector3(size).into_value())?;
            ok(Value::Table(t))
        }
        ("UGCValidationService", "GetPropertyValue") => {
            security::check_method_identity(lua, owner, name)?;
            let r = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            let prop = str_arg(args, 2)?;
            let v = {
                let w = world(lua)?;
                w.d().prop(r, &prop)
            };
            match v {
                Some(variant) => ok(variant_to_lua(lua, &variant, None)?),
                None => ok(Value::Nil),
            }
        }
        ("UGCValidationService", "IsDeformedLayeredClothingOutOfRenderBounds") => {
            security::check_method_identity(lua, owner, name)?;
            let acc = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            {
                let w = world(lua)?;
                let is_acc = w.d().dom.get_by_ref(acc).is_some_and(|i| rustudio_core::doc::is_a(i.class.as_str(), "Accessory"));
                if !is_acc { return Err(rt_err("Unable to cast value to Accessory")); }
            }
            ok(Value::Boolean(false))
        }
        ("UGCValidationService", "IsEditableMeshNumCoplanarIntersectionsOverLimit") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let limit = int64_arg(args, 2)?;
            let scale = vec3_value(args, 3)?;
            bool_arg(args, 4)?;
            // Estimate: duplicated triangles (shared vertex triples,
            // scaled) stand in for coplanar intersection pairs.
            let key = |p: glam::Vec3| (p.x.to_bits(), p.y.to_bits(), p.z.to_bits());
            let mut seen = std::collections::HashSet::new();
            let mut dup = 0i64;
            for tri in data.positions.chunks_exact(3) {
                let mut ks = [key(tri[0] * scale), key(tri[1] * scale), key(tri[2] * scale)];
                ks.sort();
                if !seen.insert(ks) {
                    dup += 1;
                }
            }
            ok(Value::Boolean(dup > limit.max(0)))
        }
        ("UGCValidationService", "RegisterAlternateMesh") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            binary_arg(args, 2)?;
            nothing()
        }
        ("UGCValidationService", "RegisterUGCValidationFunction") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::Function(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to function", v.type_name()))),
            }
            // No validation pipeline here invokes registered functions.
            nothing()
        }
        ("UGCValidationService", "ReportUGCValidationCounter") => {
            security::check_method_identity(lua, owner, name)?;
            bool_arg(args, 1)?;
            str_arg(args, 2)?;
            nothing()
        }
        ("UGCValidationService", "ReportUGCValidationFailureTelemetry") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            nothing()
        }
        ("UGCValidationService", "ReportUGCValidationTelemetry") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            match arg(args, 2) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Dictionary", v.type_name()))),
            }
            nothing()
        }
        ("UGCValidationService", "ResetCollisionFidelity") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            enum_arg(args, 2, "CollisionFidelity")?;
            nothing()
        }
        ("UGCValidationService", "ResetCollisionFidelityWithEditableMeshDataLua") => {
            security::check_method_identity(lua, owner, name)?;
            let part = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            {
                let w = world(lua)?;
                let is_part = w.d().dom.get_by_ref(part).is_some_and(|i| rustudio_core::doc::is_a(i.class.as_str(), "MeshPart"));
                if !is_part { return Err(rt_err("Unable to cast value to MeshPart")); }
            }
            editable_mesh_arg(args, 2)?;
            enum_arg(args, 3, "CollisionFidelity")?;
            nothing()
        }
        ("UGCValidationService", "SetMeshIdBlocking") => {
            security::check_method_identity(lua, owner, name)?;
            let part = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            let mesh_id = str_arg(args, 2)?;
            if let Some(i) = world(lua)?.dm().dom.get_by_ref_mut(part) {
                i.properties.insert(rbx_dom_weak::ustr("MeshId"), Variant::ContentId(mesh_id.into()));
            }
            nothing()
        }
        ("UGCValidationService", "ValidateDynamicHeadEditableMesh" | "ValidateSkinnedEditableMesh") => {
            security::check_method_identity(lua, owner, name)?;
            let (r, data) = editable_mesh_arg(args, 1)?;
            // Estimate: structural validity (non-empty, finite, UVs in
            // range); skinned meshes also need bones.
            let mut valid = !data.positions.is_empty()
                && data.positions.iter().all(|p| p.is_finite())
                && data.uvs.iter().all(|u| (0.0..=1.0).contains(&u.x) && (0.0..=1.0).contains(&u.y));
            if name == "ValidateSkinnedEditableMesh" {
                valid = valid && !crate::runtime::editable::editable_mesh_joint_names(r, false).is_empty();
            }
            ok(Value::Boolean(valid))
        }
        ("UGCValidationService", "ValidateEditableMeshCageUVCoincident") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            ok(Value::Boolean(unique_uv_bits(&data).len() == unique_positions(&data).len()))
        }
        ("UGCValidationService", "ValidateEditableMeshCageUVTriangleArea") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let mut valid = true;
            for tri in data.uvs.chunks_exact(3) {
                let area2 = ((tri[1].x - tri[0].x) * (tri[2].y - tri[0].y)
                    - (tri[1].y - tri[0].y) * (tri[2].x - tri[0].x)).abs();
                if area2 <= 0.0 {
                    valid = false;
                }
            }
            ok(Value::Boolean(valid))
        }
        ("UGCValidationService", "ValidateEditableMeshFacialBounds") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let bounds_scale = float_arg(args, 2)?;
            let part_size = vec3_value(args, 3)?;
            let size = data.max - data.min;
            let valid = size.x as f64 <= part_size.x as f64 * bounds_scale
                && size.y as f64 <= part_size.y as f64 * bounds_scale
                && size.z as f64 <= part_size.z as f64 * bounds_scale;
            ok(Value::Boolean(valid))
        }
        ("UGCValidationService", "ValidateEditableMeshFacialExpressiveness") => {
            security::check_method_identity(lua, owner, name)?;
            editable_mesh_arg(args, 1)?;
            float_arg(args, 2)?;
            vec3_value(args, 3)?;
            // No neutral-vs-expression delta is computable from one mesh.
            ok(Value::Number(0.0))
        }
        ("UGCValidationService", "ValidateEditableMeshMisMatchUV") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, inner) = editable_mesh_arg(args, 1)?;
            let (_, outer) = editable_mesh_arg(args, 2)?;
            ok(Value::Boolean(unique_uv_bits(&inner) == unique_uv_bits(&outer)))
        }
        ("UGCValidationService", "ValidateEditableMeshOverlappingVertices") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            // Estimate: no degenerate triangles and no duplicated
            // triangles (distinct vertices sharing one position cannot
            // be told apart from a soup alone).
            let key = |p: glam::Vec3| (p.x.to_bits(), p.y.to_bits(), p.z.to_bits());
            let mut seen = std::collections::HashSet::new();
            let mut valid = true;
            for tri in data.positions.chunks_exact(3) {
                if tri[0] == tri[1] || tri[1] == tri[2] || tri[0] == tri[2] {
                    valid = false;
                }
                let mut ks = [key(tri[0]), key(tri[1]), key(tri[2])];
                ks.sort();
                if !seen.insert(ks) {
                    valid = false;
                }
            }
            ok(Value::Boolean(valid))
        }
        ("UGCValidationService", "ValidateEditableMeshTriangleArea") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let mut valid = true;
            for tri in data.positions.chunks_exact(3) {
                if (tri[1] - tri[0]).cross(tri[2] - tri[0]).length_squared() <= 0.0 {
                    valid = false;
                }
            }
            ok(Value::Boolean(valid))
        }
        ("UGCValidationService", "ValidateEditableMeshUVDuplicates") => {
            security::check_method_identity(lua, owner, name)?;
            let refs = vec2_list(args, 1)?;
            let (_, data) = editable_mesh_arg(args, 2)?;
            let refset: std::collections::HashSet<(u32, u32)> =
                refs.iter().map(|u| (u.x.to_bits(), u.y.to_bits())).collect();
            let count = unique_uv_bits(&data).intersection(&refset).count();
            ok(Value::Integer(count as i64))
        }
        ("UGCValidationService", "ValidateEditableMeshUVSpace") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let valid = data.uvs.iter().all(|u| (-1e-6..=1.0 + 1e-6).contains(&u.x) && (-1e-6..=1.0 + 1e-6).contains(&u.y));
            ok(Value::Boolean(valid))
        }
        ("UGCValidationService", "ValidateEditableMeshUVValuesInReference") => {
            security::check_method_identity(lua, owner, name)?;
            let refs = vec2_list(args, 1)?;
            let (_, data) = editable_mesh_arg(args, 2)?;
            let refset: std::collections::HashSet<(u32, u32)> =
                refs.iter().map(|u| (u.x.to_bits(), u.y.to_bits())).collect();
            ok(Value::Boolean(unique_uv_bits(&data).is_subset(&refset)))
        }
        ("UGCValidationService", "ValidateEditableMeshUniqueUVCount") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let required = int64_arg(args, 2)?;
            ok(Value::Boolean(unique_uv_bits(&data).len() as i64 >= required.max(0)))
        }
        ("UGCValidationService", "ValidateEditableMeshVertColors") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, data) = editable_mesh_arg(args, 1)?;
            let include_alpha = bool_arg(args, 2)?;
            // Estimate: alpha is only policed when asked for; RGB is
            // always in range by construction here.
            let valid = !include_alpha || data.colors.iter().all(|c| c.w == 1.0);
            ok(Value::Boolean(valid))
        }
        ("UGCValidationService", "ValidateHSRMeshIds") => {
            security::check_method_identity(lua, owner, name)?;
            let wrap = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            let hsr = opt_inst(&arg(args, 2)).ok_or_else(|| rt_err("Argument 2 missing or nil"))?;
            let (a, b) = {
                let w = world(lua)?;
                let d = w.d();
                let ga = |r: Ref| match d.prop(r, "MeshId") {
                    Some(Variant::ContentId(c)) => c.as_str().to_string(),
                    _ => String::new(),
                };
                (ga(wrap), ga(hsr))
            };
            ok(Value::Boolean(a == b))
        }
        ("UGCValidationService", "ValidateLeaderSkinnedVertsNearCageIslands") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, render) = editable_mesh_arg(args, 1)?;
            let (_, cage) = editable_mesh_arg(args, 2)?;
            vec2_list(args, 3)?;
            cframe_value(args, 4)?;
            let threshold = float_arg(args, 5)? as f32;
            // Estimate: every render vertex within the threshold of a
            // cage vertex (untransformed local spaces).
            let cage_pts = unique_positions(&cage);
            let step = (cage_pts.len() / 512).max(1);
            let thresh2 = threshold * threshold;
            let mut valid = true;
            for p in unique_positions(&render) {
                let mut best = f32::MAX;
                let mut j = 0;
                while j < cage_pts.len() {
                    best = best.min(p.distance_squared(cage_pts[j]));
                    if best <= thresh2 {
                        break;
                    }
                    j += step;
                }
                if best > thresh2 {
                    valid = false;
                    break;
                }
            }
            ok(Value::Boolean(valid))
        }
        ("UGCValidationService", "ValidatePartBBoxAfterFullFacs") => {
            security::check_method_identity(lua, owner, name)?;
            let (_, head) = editable_mesh_arg(args, 1)?;
            let (_, part) = editable_mesh_arg(args, 2)?;
            let head_scale = vec3_value(args, 3)?;
            let part_scale = vec3_value(args, 4)?;
            let mult = float_arg(args, 5)? as f32;
            let head_size = (head.max - head.min) * head_scale;
            let part_size = (part.max - part.min) * part_scale;
            let valid = part_size.x <= head_size.x * mult
                && part_size.y <= head_size.y * mult
                && part_size.z <= head_size.z * mult;
            ok(Value::Boolean(valid))
        }
        // ---------------------------------------------------- WebViewService
        ("WebViewService", "IsAvailable") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Boolean(webview_host().is_some_and(|h| h.available())))
        }
        ("WebViewService", "CloseWindow") => {
            security::check_method_identity(lua, owner, name)?;
            let was_open = {
                let mut st = state(lua)?;
                let was = st.wv_open;
                st.wv_open = false;
                was
            };
            if was_open {
                if let Some(h) = webview_host() {
                    h.close();
                }
                fire_sync(lua, this, "OnWindowClosed", vec![]);
            }
            nothing()
        }
        ("WebViewService", "OpenWindow" | "MutateWindow") => {
            security::check_method_identity(lua, owner, name)?;
            let url = str_arg(args, 1)?;
            let mut visible: Option<bool> = None;
            for (ix, kind) in [(2, "string"), (3, "bool"), (4, "string"), (5, "string"), (6, "bool"), (7, "bool")] {
                match arg(args, ix) {
                    Value::Nil => {}
                    Value::String(_) if kind == "string" => {}
                    Value::Boolean(b) if kind == "bool" => {
                        if ix == 3 {
                            visible = Some(b);
                        }
                    }
                    v => return Err(rt_err(format!("Unable to cast {} to {kind}", v.type_name()))),
                }
            }
            // title/searchType/transitionAnimation/showDomainAsTitle/
            // backButtonVisible have no surface in a bare system WebView.
            let show = visible.unwrap_or(true);
            {
                let mut st = state(lua)?;
                st.wv_open = true;
                st.wv_url = url.clone();
                st.wv_visible = show;
            }
            if let Some(h) = webview_host() {
                if h.available() {
                    h.open(&url, show);
                }
            }
            nothing()
        }
        ("WebViewService", "OpenWindowV2") => {
            security::check_method_identity(lua, owner, name)?;
            let url = str_arg(args, 1)?;
            match arg(args, 2) {
                Value::UserData(_) | Value::Table(_) | Value::Nil => {}
                v => return Err(rt_err(format!("Unable to cast {} to WebViewParams", v.type_name()))),
            }
            // WebViewParams is a Full-dump struct type; accept a
            // dictionary carrying a visibility flag under any of the
            // spellings in use.
            let mut show = true;
            if let Value::Table(t) = arg(args, 2) {
                for key in ["Visible", "IsVisible", "isVisible", "visible"] {
                    if let Ok(Value::Boolean(b)) = t.get::<Value>(key) {
                        show = b;
                        break;
                    }
                }
            }
            {
                let mut st = state(lua)?;
                st.wv_open = true;
                st.wv_url = url.clone();
                st.wv_visible = show;
            }
            if let Some(h) = webview_host() {
                if h.available() {
                    h.open(&url, show);
                }
            }
            nothing()
        }
        // ---------------------------------------------------- PlayerViewService
        ("PlayerViewService", "GetDeviceCameraCFrameForSelfView") => {
            security::check_method_identity(lua, owner, name)?;
            let xf = {
                let w = world(lua)?;
                let d = w.d();
                let cam = d.find_child(d.dom.root_ref(), "Workspace").and_then(|ws| match d.prop(ws, "CurrentCamera") {
                    Some(Variant::Ref(c)) => Some(c),
                    _ => None,
                });
                cam.and_then(|c| match d.prop(c, "CFrame") {
                    Some(Variant::CFrame(cf)) => Some(rustudio_core::math::Xform::from_cframe(&cf)),
                    _ => None,
                })
            };
            let xf = xf.unwrap_or(rustudio_core::math::Xform { pos: glam::Vec3::ZERO, rot: glam::Mat3::IDENTITY });
            ok(mlua::IntoLua::into_lua(crate::ltypes::LCFrame(xf), lua)?)
        }
        ("PlayerViewService", "OnCameraCFrameReplicationRequest") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("PlayerViewService", "UpdateDeviceCFrame") => {
            security::check_method_identity(lua, owner, name)?;
            let player = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            {
                let w = world(lua)?;
                let is_player = w.d().dom.get_by_ref(player).is_some_and(|i| rustudio_core::doc::is_a(i.class.as_str(), "Player"));
                if !is_player { return Err(rt_err("Unable to cast value to Player")); }
            }
            cframe_value(args, 2)?;
            int64_arg(args, 3)?;
            nothing()
        }
        // ---------------------------------------------------- CoreScriptSyncService
        ("CoreScriptSyncService", "GetScriptFilePath") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            // Core scripts are not files in this client.
            ok(Value::Nil)
        }
        // ---------------------------------------------------- ScriptDebuggerService
        // No debugger backend drives breakpoints/evaluation here; the
        // members validate and report the empty state.
        ("ScriptDebuggerService", "AddBreakpoint") => {
            security::check_method_identity(lua, owner, name)?;
            let script = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            let line = match arg(args, 2) {
                Value::Table(t) => match t.get::<Value>("Line") {
                    Ok(Value::Integer(n)) => n,
                    Ok(Value::Number(n)) => n as i64,
                    _ => 0,
                },
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Dictionary", v.type_name()))),
            };
            {
                let mut st = state(lua)?;
                if !st.breakpoints.contains(&(script, line)) {
                    st.breakpoints.push((script, line));
                }
            }
            let t = lua.create_table()?;
            t.set("Line", line)?;
            ok(Value::Table(t))
        }
        ("ScriptDebuggerService", "ClearBreakpoints") => {
            security::check_method_identity(lua, owner, name)?;
            state(lua)?.breakpoints.clear();
            nothing()
        }
        ("ScriptDebuggerService", "Pause") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("ScriptDebuggerService", "Evaluate" | "GetStackTrace" | "GetRootVariables" | "GetVariables") => {
            security::check_method_identity(lua, owner, name)?;
            match name {
                "Evaluate" => {
                    str_arg(args, 1)?;
                    match arg(args, 2) {
                        Value::Integer(_) | Value::Number(_) | Value::Nil => {}
                        v => return Err(rt_err(format!("Unable to cast {} to int", v.type_name()))),
                    }
                }
                "GetStackTrace" => {
                    int64_arg(args, 1)?;
                    match arg(args, 2) {
                        Value::Integer(_) | Value::Number(_) | Value::Nil => {}
                        v => return Err(rt_err(format!("Unable to cast {} to int", v.type_name()))),
                    }
                }
                _ => {
                    int64_arg(args, 1)?;
                }
            }
            ok(Value::Table(lua.create_table()?))
        }
        ("ScriptDebuggerService", "GetThreads") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("ScriptDebuggerService", "RemoveBreakpoint") => {
            security::check_method_identity(lua, owner, name)?;
            let script = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            let line = int64_arg(args, 2)?;
            let mut st = state(lua)?;
            let before = st.breakpoints.len();
            st.breakpoints.retain(|b| *b != (script, line));
            ok(Value::Boolean(st.breakpoints.len() != before))
        }
        ("ScriptDebuggerService", "SetExceptionBreakMode") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "DebugBreakModeType")?;
            nothing()
        }
        // ---------------------------------------------------- AssetManagerService
        // The Studio asset manager (aliases/places/packages) has no
        // backing store here: members validate and report empty/zero.
        ("AssetManagerService", "AddNewPlace" | "GetMeshIdFromAliasName" | "GetTextureIdFromAliasName") => {
            security::check_method_identity(lua, owner, name)?;
            if name != "AddNewPlace" {
                str_arg(args, 1)?;
            }
            ok(Value::Integer(0))
        }
        ("AssetManagerService", "GetMeshIdFromAssetId" | "GetTextureIdFromAssetId") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            ok(Value::Integer(0))
        }
        ("AssetManagerService", "CreateAlias" | "RenameAlias") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            int64_arg(args, 2)?;
            str_arg(args, 3)?;
            if name == "RenameAlias" {
                str_arg(args, 4)?;
            }
            nothing()
        }
        ("AssetManagerService", "DeleteAlias") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            nothing()
        }
        ("AssetManagerService", "InsertAudio" | "InsertVideo" | "RenameModel" | "RenamePlace") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            str_arg(args, 2)?;
            nothing()
        }
        ("AssetManagerService", "InsertImage" | "InsertModel" | "InsertPackage" | "OpenPlace" | "RemovePlace" | "ShowPackageDetails" | "UpdateAllPackages" | "ViewPackageOnWebsite") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            nothing()
        }
        ("AssetManagerService", "InsertImages") => {
            security::check_method_identity(lua, owner, name)?;
            match arg(args, 1) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 1 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
            }
            nothing()
        }
        ("AssetManagerService", "InsertMesh") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            bool_arg(args, 2)?;
            int64_arg(args, 3)?;
            nothing()
        }
        ("AssetManagerService", "InsertMeshesWithLocation") => {
            security::check_method_identity(lua, owner, name)?;
            for ix in 1..=2 {
                match arg(args, ix) {
                    Value::Table(_) => {}
                    Value::Nil => return Err(rt_err(format!("Argument {ix} missing or nil"))),
                    v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
                }
            }
            nothing()
        }
        // ---------------------------------------------------- AssetImportService
        ("AssetImportService", "GetAllPresets" | "GetFilesInDirAsync" | "GetPreset") => {
            security::check_method_identity(lua, owner, name)?;
            if name != "GetAllPresets" {
                str_arg(args, 1)?;
            }
            ok(Value::Table(lua.create_table()?))
        }
        ("AssetImportService", "PickFileWithPromptAsync" | "PickImageFileWithPrompt" | "PickMeshFileWithPrompt") => {
            security::check_method_identity(lua, owner, name)?;
            ok(s(lua, "")?)
        }
        ("AssetImportService", "PickMultipleFilesWithPrompt") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("AssetImportService", "RemovePreset" | "StartSessionWithPath" | "StartSessionWithPathAsync" | "StartSingleFileWatch" | "StopSingleFileWatch") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            if name.starts_with("StartSession") {
                // No import session machinery in this client.
                ok(Value::Nil)
            } else {
                nothing()
            }
        }
        ("AssetImportService", "SavePreset") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            match arg(args, 2) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Dictionary", v.type_name()))),
            }
            ok(Value::Boolean(false))
        }
        // ---------------------------------------------------- DeferredAssetManagerService
        // Status derives from the core asset fetch state (queue depth,
        // failure log cursor, status generation); see State::prefetch_*.
        ("DeferredAssetManagerService", "CancelPrefetch") => {
            security::check_method_identity(lua, owner, name)?;
            // The asset layer has no cancellation primitive: reset the
            // tracking baseline so later polls measure from here.
            let mut st = state(lua)?;
            st.prefetch_cursor = rustudio_core::assets::content_failures_since(0).0;
            st.prefetch_gen = rustudio_core::assets::content_status_generation();
            st.prefetch_status = 0;
            st.prefetch_seen = false;
            nothing()
        }
        ("DeferredAssetManagerService", "GetPrefetchDownloadStatus") => {
            security::check_method_identity(lua, owner, name)?;
            let (status, changed) = {
                let mut st = state(lua)?;
                let queue = rustudio_core::assets::content_queue_size();
                let gen = rustudio_core::assets::content_status_generation();
                let status = if queue > 0 {
                    st.prefetch_seen = true;
                    1
                } else {
                    let (cursor, failures) = rustudio_core::assets::content_failures_since(st.prefetch_cursor);
                    st.prefetch_cursor = cursor;
                    if !failures.is_empty() {
                        st.prefetch_seen = true;
                        3
                    } else if st.prefetch_status == 3 && gen == st.prefetch_gen {
                        3
                    } else if st.prefetch_seen || gen != st.prefetch_gen {
                        st.prefetch_seen = true;
                        2
                    } else {
                        0
                    }
                };
                st.prefetch_gen = gen;
                let changed = status != st.prefetch_status;
                st.prefetch_status = status;
                (status, changed)
            };
            if changed {
                fire_sync(lua, this, "PrefetchDownloadStatusChanged", vec![enum_val(lua, "PrefetchDownloadStatus", status)?]);
            }
            ok(enum_val(lua, "PrefetchDownloadStatus", status)?)
        }
        // ---------------------------------------------------- live-client batch: providers / browser / misc
        ("AnimationClipProvider", "GetAnimationClip") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            ok(Value::Nil)
        }
        ("AnimationClipProvider", "GetAnimationClipById") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            bool_arg(args, 2)?;
            ok(Value::Nil)
        }
        ("AnimationClipProvider", "GetAnimationNodeDefinition") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "AnimationNodeType")?;
            ok(Value::Table(lua.create_table()?))
        }
        ("AnimationClipProvider", "GetAnimationNodeTypes") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("AnimationClipProvider" | "KeyframeSequenceProvider", "GetMemStats") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("KeyframeSequenceProvider", "GetKeyframeSequence") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            ok(Value::Nil)
        }
        ("KeyframeSequenceProvider", "GetKeyframeSequenceById") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            bool_arg(args, 2)?;
            ok(Value::Nil)
        }
        ("BrowserService", "CloseBrowserWindow" | "CopyAuthCookieFromBrowserToEngine" | "OpenWeChatAuthWindow") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("BrowserService", "OpenBrowserWindow" | "ExecuteJavaScript" | "SendCommand") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            nothing()
        }
        ("BrowserService", "EmitHybridEvent") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            str_arg(args, 2)?;
            str_arg(args, 3)?;
            nothing()
        }
        ("BrowserService", "OpenNativeOverlay") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            str_arg(args, 2)?;
            nothing()
        }
        ("BrowserService", "ReturnToJavaScript") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            bool_arg(args, 2)?;
            str_arg(args, 3)?;
            nothing()
        }
        ("FriendService", "GetPlatformFriends") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("OpenCloudService", "RegisterOpenCloud") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            str_arg(args, 2)?;
            match arg(args, 3) {
                Value::Function(_) => {}
                Value::Nil => return Err(rt_err("Argument 3 missing or nil")),
                _ => return Err(rt_err("Unable to cast value to Function")),
            }
            nothing()
        }
        ("OpenCloudService", "RegistrationComplete") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("PlacesService", "StartPlaySolo" | "StopPlaySolo") => {
            security::check_method_identity(lua, owner, name)?;
            nothing()
        }
        ("PublishService", "PublishDescendantAssets") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            ok(Value::Boolean(false))
        }
        ("ScriptProfilerService", "SaveScriptProfilingData") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            str_arg(args, 2)?;
            ok(s(lua, "")?)
        }
        ("ServiceVisibilityService", "SetServiceVisibilityPreference") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            bool_arg(args, 2)?;
            nothing()
        }
        ("SlimContentProvider", "GetContentMemoryData") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Table(lua.create_table()?))
        }
        ("VideoService", "GameStreamingEnabled") => {
            security::check_method_identity(lua, owner, name)?;
            ok(Value::Boolean(false))
        }
        // ---------------------------------------------------- AuroraService / AuroraScriptService
        // (classes from the Full dump, absent from the pinned dump: gated
        // by their Full-dump security tags. No rollback/prediction physics
        // exists in this client, but the bookkeeping surface is real: the
        // predicted-instance set, the world step counter advanced by
        // StepPhysics and input-recording replay, and the recorded lag.)
        ("AuroraService", "GetPredictedInstances") => {
            security::check_security_tag(lua, "call", name, "None")?;
            let predicted = state(lua)?.aurora_predicted.clone();
            let t = lua.create_table()?;
            for (i, r) in predicted.iter().enumerate() {
                t.set(i + 1, inst_value(lua, *r)?)?;
            }
            ok(Value::Table(t))
        }
        ("AuroraService", "GetRemoteWorldStepId" | "GetWorldStepId") => {
            security::check_security_tag(lua, "call", name, "None")?;
            ok(Value::Integer(state(lua)?.aurora_step))
        }
        ("AuroraService", "GetServerView") => {
            security::check_security_tag(lua, "call", name, "None")?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            ok(Value::Nil)
        }
        ("AuroraService", "IsInstancePredicted") => {
            security::check_security_tag(lua, "call", name, "None")?;
            let target = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            ok(Value::Boolean(state(lua)?.aurora_predicted.contains(&target)))
        }
        ("AuroraService", "PlayInputRecording") => {
            security::check_security_tag(lua, "call", name, "None")?;
            let mut st = state(lua)?;
            st.aurora_step += st.aurora_recorded_steps;
            st.aurora_recording = false;
            nothing()
        }
        ("AuroraService", "StartInputRecording") => {
            security::check_security_tag(lua, "call", name, "None")?;
            let mut st = state(lua)?;
            st.aurora_recording = true;
            st.aurora_recorded_steps = 0;
            nothing()
        }
        ("AuroraService", "StopInputRecording") => {
            security::check_security_tag(lua, "call", name, "None")?;
            state(lua)?.aurora_recording = false;
            nothing()
        }
        ("AuroraService", "SetReplicationLag") => {
            security::check_security_tag(lua, "call", name, "None")?;
            let lag = float_arg(args, 1)?;
            state(lua)?.aurora_lag = lag;
            nothing()
        }
        ("AuroraService", "ShowDebugVisualizer") => {
            security::check_security_tag(lua, "call", name, "None")?;
            bool_arg(args, 1)?;
            nothing()
        }
        ("AuroraService", "StartPrediction" | "UpdateProperties") => {
            security::check_security_tag(lua, "call", name, "None")?;
            let target = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            let mut st = state(lua)?;
            if !st.aurora_predicted.contains(&target) {
                st.aurora_predicted.push(target);
            }
            nothing()
        }
        ("AuroraService", "StopPrediction") => {
            security::check_security_tag(lua, "call", name, "None")?;
            let target = opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            state(lua)?.aurora_predicted.retain(|r| *r != target);
            nothing()
        }
        ("AuroraService", "StepPhysics") => {
            security::check_security_tag(lua, "call", name, "None")?;
            // Ungated in the Full dump: missing arguments take the
            // inert defaults (0 steps, no instances), as the gated
            // path answered; present-but-wrong-typed still errors.
            let steps = match arg(args, 1) {
                Value::Nil => 0,
                _ => int64_arg(args, 1)?,
            };
            let mut extra = Vec::new();
            match arg(args, 2) {
                Value::Table(t) => {
                    for v in t.sequence_values::<Value>() {
                        if let Ok(v) = v {
                            if let Some(r) = opt_inst(&v) {
                                extra.push(r);
                            }
                        }
                    }
                }
                Value::Nil => {}
                v => return Err(rt_err(format!("Unable to cast {} to Array", v.type_name()))),
            }
            let mut st = state(lua)?;
            st.aurora_step += steps;
            if st.aurora_recording {
                st.aurora_recorded_steps += steps;
            }
            for r in extra {
                if !st.aurora_predicted.contains(&r) {
                    st.aurora_predicted.push(r);
                }
            }
            nothing()
        }
        ("AuroraScriptService", "FindBinding") => {
            security::check_security_tag(lua, "call", name, "None")?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            str_arg(args, 2)?;
            ok(Value::Nil)
        }
        ("AuroraScriptService", "FindBindings" | "getBehaviorsForInstance") => {
            security::check_security_tag(lua, "call", name, "None")?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            ok(Value::Table(lua.create_table()?))
        }
        ("AuroraScriptService", "GetAllCollections" | "getBehaviors" | "getInstancesForBehavior") => {
            security::check_security_tag(lua, "call", name, "None")?;
            if name == "getInstancesForBehavior" {
                opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            }
            ok(Value::Table(lua.create_table()?))
        }
        ("AuroraScriptService", "GetLocalFrameId") => {
            security::check_security_tag(lua, "call", name, "None")?;
            ok(Value::Integer(state(lua)?.aurora_step))
        }
        ("AuroraScriptService", "SendMessage") => {
            security::check_security_tag(lua, "call", name, "None")?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            str_arg(args, 2)?;
            str_arg(args, 3)?;
            nothing()
        }
        ("AuroraScriptService", "getBehaviorObjects") => {
            security::check_security_tag(lua, "call", name, "RobloxScriptSecurity")?;
            ok(Value::Table(lua.create_table()?))
        }
        // ---------------------------------------------------- DataModelPatchService / BulkImportService
        // (Full-dump classes with no published signatures: permissive
        // validated-by-presence arms returning the inert typed result)
        ("DataModelPatchService", "GetLuaVersion") => {
            security::check_security_tag(lua, "call", name, "RobloxScriptSecurity")?;
            ok(s(lua, "")?)
        }
        ("DataModelPatchService", "GetPatch") => {
            security::check_security_tag(lua, "call", name, "RobloxScriptSecurity")?;
            ok(Value::Nil)
        }
        ("DataModelPatchService", "RegisterPatch" | "UpdatePatch") => {
            security::check_security_tag(lua, "call", name, "RobloxScriptSecurity")?;
            nothing()
        }
        ("BulkImportService", "LaunchBulkImport" | "ShowBulkImportView") => {
            security::check_security_tag(lua, "call", name, "RobloxScriptSecurity")?;
            nothing()
        }
        // ---------------------------------------------------- MarketplaceService prompt plumbing
        // The purchase prompts themselves are driven by web_social's
        // purchase flow (which fires the Requested/Finished events); bulk
        // purchase (above) and the native completion signals are here.
        ("MarketplaceService", "SignalPromptPurchaseFinished") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            int64_arg(args, 2)?;
            bool_arg(args, 3)?;
            fire_sync(lua, this, "PromptPurchaseFinished", vec![arg(args, 1).clone(), arg(args, 2).clone(), arg(args, 3).clone()]);
            nothing()
        }
        ("MarketplaceService", "SignalPromptProductPurchaseFinished") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            int64_arg(args, 2)?;
            bool_arg(args, 3)?;
            fire_sync(lua, this, "PromptProductPurchaseFinished", vec![arg(args, 1).clone(), arg(args, 2).clone(), arg(args, 3).clone()]);
            nothing()
        }
        ("MarketplaceService", "SignalPromptGamePassPurchaseFinished") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            int64_arg(args, 2)?;
            bool_arg(args, 3)?;
            fire_sync(lua, this, "PromptGamePassPurchaseFinished", vec![arg(args, 1).clone(), arg(args, 2).clone(), arg(args, 3).clone()]);
            nothing()
        }
        ("MarketplaceService", "SignalPromptBundlePurchaseFinished") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            int64_arg(args, 2)?;
            bool_arg(args, 3)?;
            fire_sync(lua, this, "PromptBundlePurchaseFinished", vec![arg(args, 1).clone(), arg(args, 2).clone(), arg(args, 3).clone()]);
            nothing()
        }
        ("MarketplaceService", "SignalPromptPremiumPurchaseFinished") => {
            security::check_method_identity(lua, owner, name)?;
            bool_arg(args, 1)?;
            fire_sync(lua, this, "PromptPremiumPurchaseFinished", vec![]);
            nothing()
        }
        ("MarketplaceService", "SignalPromptSubscriptionPurchaseFinished") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            bool_arg(args, 2)?;
            fire_sync(lua, this, "PromptSubscriptionPurchaseFinished", vec![Value::Nil, arg(args, 1).clone(), arg(args, 2).clone()]);
            nothing()
        }
        ("MarketplaceService", "SignalPromptRobloxSubscriptionPurchaseFinished") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            bool_arg(args, 2)?;
            fire_sync(lua, this, "PromptRobloxSubscriptionPurchaseFinished", vec![Value::Nil, arg(args, 2).clone()]);
            nothing()
        }
        ("MarketplaceService", "SignalPromptBulkPurchaseFinished") => {
            security::check_method_identity(lua, owner, name)?;
            enum_arg(args, 1, "MarketplaceBulkPurchasePromptStatus")?;
            match arg(args, 2) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Dictionary", v.type_name()))),
            }
            fire_sync(lua, this, "PromptBulkPurchaseFinished", vec![Value::Nil, arg(args, 1).clone(), arg(args, 2).clone()]);
            nothing()
        }
        ("MarketplaceService", "PromptCollectiblesPurchase") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            int64_arg(args, 2)?;
            str_arg(args, 3)?;
            str_arg(args, 4)?;
            str_arg(args, 5)?;
            int64_arg(args, 6)?;
            fire_sync(lua, this, "PromptCollectiblesPurchaseRequested", vec![
                arg(args, 1).clone(), arg(args, 2).clone(), arg(args, 3).clone(),
                arg(args, 4).clone(), arg(args, 5).clone(), arg(args, 6).clone(),
                s(lua, "")?, s(lua, "")?,
            ]);
            nothing()
        }
        ("MarketplaceService", "PromptRobloxPurchase") => {
            security::check_method_identity(lua, owner, name)?;
            int64_arg(args, 1)?;
            bool_arg(args, 2)?;
            fire_sync(lua, this, "PromptRobloxPurchaseRequested", vec![arg(args, 1).clone(), arg(args, 2).clone()]);
            nothing()
        }
        ("MarketplaceService", "PromptNativePurchase") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            str_arg(args, 2)?;
            nothing()
        }
        ("MarketplaceService", "PromptNativePurchaseWithContext") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            match arg(args, 2) {
                Value::Table(_) => {}
                Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
                v => return Err(rt_err(format!("Unable to cast {} to Dictionary", v.type_name()))),
            }
            nothing()
        }
        ("MarketplaceService", "PromptNativePurchaseWithLocalPlayer") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            nothing()
        }
        ("MarketplaceService", "PromptNativePurchaseWithLocalPlayerWithPaymentSessionId") => {
            security::check_method_identity(lua, owner, name)?;
            str_arg(args, 1)?;
            str_arg(args, 2)?;
            nothing()
        }
        ("MarketplaceService", "PromptNativePurchaseWithPaymentSessionId") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            str_arg(args, 2)?;
            str_arg(args, 3)?;
            nothing()
        }
        ("MarketplaceService", "PromptThirdPartyPurchase") => {
            security::check_method_identity(lua, owner, name)?;
            opt_inst(&arg(args, 1)).ok_or_else(|| rt_err("Argument 1 missing or nil"))?;
            str_arg(args, 2)?;
            nothing()
        }
        (owner, name) if gated::GATED_INERT.iter().any(|(c, m, _, _)| *c == owner && *m == name) => {
            gated_inert_call(lua, owner, name)
        }
        _ => Err(rt_err(format!("{name} is not a valid member of {class}"))),
    }
}

fn encoding_call(lua: &Lua, name: &str, args: &MultiValue) -> mlua::Result<MultiValue> {
    let buf = |v: Vec<u8>| -> mlua::Result<MultiValue> { ok(Value::Buffer(lua.create_buffer(v)?)) };
    match name {
        "Base64Encode" => buf(encoding::base64_encode(&buffer_arg(args, 1)?)),
        "Base64Decode" => {
            let b = buffer_arg(args, 1)?;
            buf(encoding::base64_decode(&b).ok_or_else(|| rt_err("Base64Decode: input is not a base64 string"))?)
        }
        "ComputeStringHash" => {
            let data = match arg(args, 1) {
                Value::String(st) => st.as_bytes().to_vec(),
                Value::Integer(n) => n.to_string().into_bytes(),
                Value::Number(n) => lua.create_string(n.to_string())?.as_bytes().to_vec(),
                _ => return Err(rt_err("Argument 1 missing or nil")),
            };
            let alg = enum_arg(args, 2, "HashAlgorithm")?;
            ok(s(lua, encoding::hash(alg, &data).unwrap_or_default())?)
        }
        "ComputeBufferHash" => {
            let data = buffer_arg(args, 1)?;
            let alg = enum_arg(args, 2, "HashAlgorithm")?;
            buf(encoding::hash(alg, &data).unwrap_or_default())
        }
        "CompressBuffer" => {
            let data = buffer_arg(args, 1)?;
            enum_arg(args, 2, "CompressionAlgorithm")?;
            let level = match arg(args, 3) {
                Value::Nil => 1,
                Value::Integer(n) => n as i32,
                Value::Number(n) => n.trunc() as i32,
                _ => return Err(rt_err("Unable to cast to int")),
            };
            buf(encoding::compress(&data, level).map_err(rt_err)?)
        }
        "DecompressBuffer" => {
            let data = buffer_arg(args, 1)?;
            enum_arg(args, 2, "CompressionAlgorithm")?;
            buf(encoding::decompress(&data).map_err(rt_err)?)
        }
        "GetDecompressedBufferSize" => {
            let data = buffer_arg(args, 1)?;
            enum_arg(args, 2, "CompressionAlgorithm")?;
            ok(match encoding::decompressed_size(&data) {
                Some(n) => Value::Number(n as f64),
                None => Value::Nil,
            })
        }
        _ => Err(rt_err(format!("{name} is not a valid member of EncodingService"))),
    }
}

fn receivers_of(lua: &Lua, ev: Ref) -> mlua::Result<Vec<Ref>> {
    let list = state(lua)?.receivers.get(&ev).cloned().unwrap_or_default();
    let w = world(lua)?;
    let d = w.d();
    // Receivers saved in the place link up without a script setting Source.
    let mut out: Vec<Ref> = list.into_iter().filter(|r| d.dom.get_by_ref(*r).is_some()).collect();
    for i in d.dom.descendants_of(d.dom.root_ref()) {
        if i.class == "CustomEventReceiver"
            && matches!(i.properties.get(&"Source".into()), Some(Variant::Ref(r)) if *r == ev)
            && !out.contains(&i.referent())
        {
            out.push(i.referent());
        }
    }
    Ok(out)
}

fn rss_mb() -> f64 {
    rustudio_core::platform::resident_bytes().unwrap_or(0) as f64 / (1024.0 * 1024.0)
}

// ------------------------------------------------------------------ output

/// A line in the session output, as rustudio's own engine lines are pushed.
fn emit(lua: &Lua, level: rustudio_core::log::Level, text: String) -> mlua::Result<()> {
    world(lua)?.output.push((level, text));
    Ok(())
}

/// Turns output lines the session hasn't seen into log history and
/// LogService.MessageOut (fired deferred, as Studio does).
fn capture_output(lua: &Lua) -> mlua::Result<()> {
    let Some(st) = lua.app_data_ref::<State>() else { return Ok(()) };
    let seen = st.seen;
    drop(st);
    let (fresh, log_service) = {
        let Some(w) = lua.app_data_ref::<World>() else { return Ok(()) };
        if w.output.len() <= seen {
            return Ok(());
        }
        let fresh: Vec<(rustudio_core::log::Level, String)> = w.output[seen..].to_vec();
        let ls = w
            .doc
            .as_ref()
            .and_then(|d| d.find_child(d.dom.root_ref(), "LogService"))
            .filter(|ls| w.listening.contains(ls));
        (fresh, ls)
    };
    let now = (rustudio_core::sim_clock::epoch_secs() * 1000.0).floor() / 1000.0;
    let mut lines = Vec::with_capacity(fresh.len());
    for (level, text) in &fresh {
        let mark = STACK_MARK;
        let (t, info) = match text.strip_prefix(mark) {
            Some(r) => (r, true),
            None => (text.as_str(), false),
        };
        let msg = t.rsplit_once("  —  ").map(|(m, _)| m).unwrap_or(t).to_string();
        let ty = match level {
            rustudio_core::log::Level::Error => 3,
            rustudio_core::log::Level::Warn => 2,
            rustudio_core::log::Level::Info if info => 1,
            rustudio_core::log::Level::Info => 0,
        };
        lines.push((msg, ty, now));
    }
    {
        let mut st = state(lua)?;
        st.seen += fresh.len();
        st.history.extend(lines.iter().cloned());
        // A long session keeps its most recent lines.
        if st.history.len() > 40_000 {
            st.history.drain(..10_000);
        }
    }
    if let Some(ls) = log_service {
        for (msg, ty, _) in lines {
            let args = vec![
                Value::String(lua.create_string(&msg)?),
                enum_val(lua, "MessageType", ty)?,
                Value::Table(lua.create_table()?),
            ];
            world(lua)?.fire(ls, "MessageOut", args);
        }
    }
    Ok(())
}

/// The runtime entered a World: output already in it was seen (or drained).
pub fn on_enter(lua: &Lua) {
    let len = lua.app_data_ref::<World>().map(|w| w.output.len()).unwrap_or(0);
    if let Some(mut st) = lua.app_data_mut::<State>() {
        st.seen = len;
    }
}

/// The runtime is about to hand its World back (and its output drained).
pub fn on_leave(lua: &Lua) {
    let _ = capture_output(lua);
    if let Some(mut st) = lua.app_data_mut::<State>() {
        if let Some(t) = st.step_started.take() {
            st.heartbeat_time = t.elapsed().as_secs_f64();
        }
    }
}

// ------------------------------------------------------------------ HTTP

fn http_enabled_check(lua: &Lua, hs: Ref) -> mlua::Result<()> {
    let on = matches!(world(lua)?.d().prop(hs, "HttpEnabled"), Some(Variant::Bool(true)));
    // Plugins reach the web with HttpEnabled off (measured in Studio: a local
    // plugin's GetAsync / RequestAsync worked, no prompt).
    if on
        || matches!(
            crate::runtime::security::current(lua),
            crate::runtime::security::PLUGIN_IDENT | crate::runtime::security::BUILTIN_PLUGIN
        )
    {
        return Ok(());
    }
    let first = {
        let mut st = state(lua)?;
        !std::mem::replace(&mut st.http_hint_shown, true)
    };
    if first {
        let mark = STACK_MARK;
        emit(lua, rustudio_core::log::Level::Info, format!("{mark}Go to Experience Settings and turn on Allow HTTP requests."))?;
    }
    Err(rt_err("HTTP requests are not enabled. Enable via Experience Settings"))
}

/// `__svc_http_start(hs, method, url, headers, body)` → request id.
/// `start(...)` → id; nil, message on an error; nil, nil while a plugin's
/// HTTP permission prompt is unanswered (the Luau side waits and asks again,
/// as Studio's request waits for the prompt).
fn http_start(lua: &Lua, a: (LInst, String, Value, Option<Table>, Option<mlua::LuaString>)) -> mlua::Result<(Option<u64>, Option<String>)> {
    match http_start_inner(lua, a) {
        Ok(id) => Ok((Some(id), None)),
        Err(e) if super::is_pending(&e) => Ok((None, None)),
        Err(e) => Ok((None, Some(error_message(&e)))),
    }
}

fn http_start_inner(lua: &Lua, (hs, method, url, headers, body): (LInst, String, Value, Option<Table>, Option<mlua::LuaString>)) -> mlua::Result<u64> {
    // Checked in this order, before HttpEnabled (the real signed-in Studio
    // 0.746 with HttpEnabled off still gives these).
    let url = match url {
        Value::String(s) => s.to_str()?.to_string(),
        _ => return Err(rt_err("Invalid URL type, URL should be a string or secret.")),
    };
    let mut hv = Vec::new();
    if let Some(h) = headers {
        for p in h.pairs::<String, Value>() {
            let (k, v) = p?;
            if http::restricted_header(&k) {
                return Err(rt_err(format!("Header \"{k}\" is not allowed!")));
            }
            let v = match v {
                Value::String(s) => s.to_str()?.to_string(),
                _ => return Err(rt_err(format!("Header {k} must have its value be a string or secret!"))),
            };
            hv.push((k, v));
        }
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(rt_err("URL must be http"));
    }
    http_enabled_check(lua, hs.0)?;
    if http::is_roblox_domain(&url) {
        return Err(rt_err("HttpService is not allowed to access that Roblox resource"));
    }
    // A plugin's request asks the store's permission check (the plugin
    // domain, when registered).
    super::check_http(lua, &url)?;
    // Methods are case-sensitive ("get" fails the same way).
    if !matches!(method.as_str(), "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" | "TRACE") {
        return Err(rt_err("HttpError: Aborted"));
    }
    let place_id = match {
        let w = world(lua)?;
        let d = w.d();
        d.prop(d.dom.root_ref(), "PlaceId")
    } {
        Some(Variant::Int64(n)) => n,
        Some(Variant::Int32(n)) => n as i64,
        _ => 0,
    };
    Ok(http::start(http::Request {
        method,
        url,
        headers: http::studio_headers(hv, place_id),
        body: body.map(|b| b.as_bytes().to_vec()),
    }))
}

/// `__svc_http_internal_start(method, url, headers, body)` → request id (CoreScript / built-in plugin only).
fn http_internal_start(
    lua: &Lua,
    (method, url, headers, body): (Value, Value, Value, Value),
) -> mlua::Result<(Option<u64>, Option<String>)> {
    if !matches!(security::current(lua), security::CORE | security::BUILTIN_PLUGIN) {
        return Ok((None, Some("HttpService.RequestInternal requires RobloxScriptSecurity".into())));
    }
    let url = match url {
        Value::String(s) => s.to_str()?.to_string(),
        _ => return Ok((None, Some("Invalid URL".into()))),
    };
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Ok((None, Some("URL must be http".into())));
    }
    let method = match method {
        Value::String(s) => s.to_str()?.to_ascii_uppercase(),
        _ => "GET".to_string(),
    };
    if !matches!(method.as_str(), "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS") {
        return Ok((None, Some("HttpError: Aborted".into())));
    }
    let mut hv = Vec::new();
    if let Value::Table(h) = headers {
        for p in h.pairs::<String, Value>() {
            if let Ok((k, Value::String(v))) = p {
                if let Ok(vs) = v.to_str() {
                    hv.push((k, vs.to_string()));
                }
            }
        }
    }
    let body_bytes = match body {
        Value::String(b) => Some(b.as_bytes().to_vec()),
        _ => None,
    };
    let id = http::start_internal(http::Request {
        method,
        url,
        headers: hv,
        body: body_bytes,
    });
    Ok((Some(id), None))
}

/// `__svc_http_poll(id)` → nil (pending), or (ok, status, message, headers, body | error).
fn http_poll(lua: &Lua, id: u64) -> mlua::Result<MultiValue> {
    let Some(r) = http::poll(id) else { return Ok(MultiValue::new()) };
    let mut out = MultiValue::new();
    match r {
        Ok(resp) => {
            out.push_back(Value::Boolean(true));
            out.push_back(Value::Integer(resp.status as i64));
            out.push_back(s(lua, resp.status_message)?);
            let h = lua.create_table()?;
            for (k, v) in resp.headers {
                h.set(k, v)?;
            }
            out.push_back(Value::Table(h));
            out.push_back(s(lua, resp.body)?);
        }
        Err(e) => {
            out.push_back(Value::Boolean(false));
            out.push_back(s(lua, e)?);
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------ WebStreamClient

/// Luau's name for a value in "Unable to cast X to Dictionary".
fn cast_name(v: &Value) -> &'static str {
    match v {
        Value::Integer(_) | Value::Number(_) => "double",
        Value::Boolean(_) => "bool",
        Value::String(_) => "string",
        v => v.type_name(),
    }
}

/// The URL a plugin's HTTP permission is asked for (ws → http, the same host).
fn permission_url(url: &str) -> String {
    if let Some(r) = url.strip_prefix("ws://") {
        format!("http://{r}")
    } else if let Some(r) = url.strip_prefix("wss://") {
        format!("https://{r}")
    } else {
        url.to_string()
    }
}

fn place_id(lua: &Lua) -> mlua::Result<i64> {
    let w = world(lua)?;
    let d = w.d();
    Ok(match d.prop(d.dom.root_ref(), "PlaceId") {
        Some(Variant::Int64(n)) => n,
        Some(Variant::Int32(n)) => n as i64,
        _ => 0,
    })
}

/// HttpService:CreateWebStreamClient(type, {Url, Method, Headers, Body}):
/// the client object at once (ConnectionState Connecting); the connection
/// opens on its own thread and Opened / MessageReceived / Error / Closed fire
/// from `step`. The request options are checked with RequestAsync's
/// wording (measured for RequestAsync in services_http.rs; reusing it here
/// is an analogy, not a measurement of this API), then HttpEnabled (plugins
/// skip it: F49, measured for RequestAsync), Roblox's domains, and a
/// plugin's HTTP permission (its prompt may still be up: the client stays
/// Connecting until it is answered). What is and isn't Studio-backed:
/// services_stream.rs's header.
fn create_stream(lua: &Lua, hs: Ref, args: &MultiValue) -> mlua::Result<MultiValue> {
    use super::Decision;
    let kind = stream::Kind::from_value(enum_arg(args, 1, "WebStreamClientType")?);
    let opts = match arg(args, 2) {
        Value::Table(t) => t,
        Value::Nil => return Err(rt_err("Argument 2 missing or nil")),
        v => return Err(rt_err(format!("Unable to cast {} to Dictionary", cast_name(&v)))),
    };
    let url = match opts.get::<Value>("Url")? {
        Value::String(u) => u.to_str()?.to_string(),
        Value::Nil => return Err(rt_err("Invalid request options")),
        _ => return Err(rt_err("Invalid URL type, URL should be a string or secret.")),
    };
    let method = match opts.get::<Value>("Method")? {
        Value::Nil => "GET".to_string(),
        v => lua.coerce_string(v)?.map(|m| m.to_string_lossy()).unwrap_or_default(),
    };
    let mut hv = Vec::new();
    match opts.get::<Value>("Headers")? {
        Value::Nil => {}
        Value::Table(h) => {
            for p in h.pairs::<String, Value>() {
                let (k, v) = p?;
                if http::restricted_header(&k) {
                    return Err(rt_err(format!("Header \"{k}\" is not allowed!")));
                }
                let v = match v {
                    Value::String(v) => v.to_str()?.to_string(),
                    _ => return Err(rt_err(format!("Header {k} must have its value be a string or secret!"))),
                };
                hv.push((k, v));
            }
        }
        _ => return Err(rt_err("Invalid request options")),
    }
    let body = match opts.get::<Value>("Body")? {
        Value::Nil => None,
        Value::String(b) => Some(b.as_bytes().to_vec()),
        _ => return Err(rt_err("Invalid request options, Body should be a string")),
    };
    if body.is_some() && (method == "GET" || method == "HEAD") && kind != stream::Kind::WebSocket {
        return Err(rt_err("Invalid request options, Body should be empty for 'GET' or 'HEAD' method"));
    }
    let schemes: &[&str] = match kind {
        stream::Kind::WebSocket => &["ws://", "wss://", "http://", "https://"],
        _ => &["http://", "https://"],
    };
    if !schemes.iter().any(|p| url.starts_with(p)) {
        return Err(rt_err("URL must be http"));
    }
    http_enabled_check(lua, hs)?;
    let purl = permission_url(&url);
    if http::is_roblox_domain(&purl) {
        return Err(rt_err("HttpService is not allowed to access that Roblox resource"));
    }
    if !matches!(method.as_str(), "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" | "TRACE") {
        return Err(rt_err("HttpError: Aborted"));
    }
    let plugin = super::running_plugin(lua);
    let decision = plugin.as_ref().and_then(|p| super::http_decision(p, &purl));
    if let Some(Decision::Deny(m)) = &decision {
        return Err(rt_err(m.clone()));
    }
    let req = stream::Request { kind, method, url, headers: http::studio_headers(hv, place_id(lua)?), body };
    let r = ext::create_any(lua, "WebStreamClient")?;
    if let Some(i) = world(lua)?.dm().dom.get_by_ref_mut(r) {
        i.name = "WebStreamClient".to_string();
    }
    let owner = crate::runtime::running_script(lua);
    let mut o = StreamObj { kind, id: None, state: 0, owner, waiting: None, ws: false };
    match (decision, plugin) {
        (Some(Decision::Pending), Some(p)) => o.waiting = Some((p, req)),
        _ => o.id = Some(stream::start(req, lua.app_data_ref::<egui::Context>().as_deref().cloned())),
    }
    state(lua)?.streams.0.insert(r, o);
    ok(inst_value(lua, r)?)
}

/// Once a frame: each client's new connection events become its signals.
fn pump_streams(lua: &Lua) -> mlua::Result<()> {
    use super::Decision;
    let refs: Vec<Ref> = state(lua)?.streams.0.keys().copied().collect();
    if refs.is_empty() {
        return Ok(());
    }
    // A client nothing holds any more (collected): its connection ends.
    let dead: Vec<Ref> = {
        let w = world(lua)?;
        let d = w.d();
        refs.iter().filter(|r| d.dom.get_by_ref(**r).is_none()).copied().collect()
    };
    let mut fires: Vec<(Ref, &'static str, Vec<Value>)> = Vec::new();
    {
        let mut st = state(lua)?;
        for r in dead {
            if let Some(o) = st.streams.0.remove(&r) {
                if let Some(id) = o.id {
                    stream::forget(id);
                }
            }
        }
        for (r, o) in st.streams.0.iter_mut() {
            let answer = o.waiting.as_ref().map(|(plugin, req)| super::http_decision(plugin, &permission_url(&req.url)));
            match answer {
                None | Some(Some(Decision::Pending)) => {}
                Some(Some(Decision::Deny(m))) => {
                    o.waiting = None;
                    o.state = 2;
                    fires.push((*r, "Error", vec![Value::Integer(0), s(lua, m)?]));
                }
                Some(_) => {
                    if let Some((_, req)) = o.waiting.take() {
                        o.id = Some(stream::start(req, lua.app_data_ref::<egui::Context>().as_deref().cloned()));
                    }
                }
            }
            let Some(id) = o.id else { continue };
            let mut ended = false;
            for ev in stream::poll(id) {
                match ev {
                    stream::Event::Opened(code, headers) => {
                        o.state = 1;
                        if o.ws {
                            fires.push((*r, "Opened", vec![]));
                        } else {
                            fires.push((*r, "Opened", vec![Value::Integer(code as i64), s(lua, headers)?]));
                        }
                    }
                    stream::Event::Message(m) => fires.push((*r, "MessageReceived", vec![s(lua, m)?])),
                    stream::Event::Error(code, m) => {
                        o.state = 2;
                        ended = true;
                        if o.ws {
                            fires.push((*r, "Closed", vec![]));
                        } else {
                            fires.push((*r, "Error", vec![Value::Integer(code), s(lua, m)?]));
                        }
                    }
                    stream::Event::Closed => {
                        o.state = 3;
                        ended = true;
                        fires.push((*r, "Closed", vec![]));
                    }
                }
            }
            if ended {
                stream::forget(id);
                o.id = None;
            }
        }
    }
    let mut w = world(lua)?;
    for (r, name, args) in fires {
        w.fire(r, name, args);
    }
    Ok(())
}

/// A plugin unloads: the clients its scripts made close (no events: none
/// of its code runs after Unloading).
pub fn close_streams_of(lua: &Lua, code: &HashSet<Ref>) {
    let Ok(mut st) = state(lua) else { return };
    for o in st.streams.0.values_mut() {
        if o.owner.is_some_and(|s| code.contains(&s)) {
            if let Some(id) = o.id.take() {
                stream::forget(id);
            }
            o.waiting = None;
            o.state = 3;
        }
    }
}

const SVC_EXTRA_LUA: &str = r#"
local M = __rs_lua_methods
-- MarketplaceService:PromptRobuxTransferAsync shows the Robux transfer
-- prompt and yields its transaction id; with no prompt to show, the
-- transfer never completes and the id is empty.
M.PromptRobuxTransferAsync = function(self, player, receiverUserId, amount)
    if player == nil then error('Argument 1 missing or nil', 2) end
    if typeof(player) ~= 'Instance' or not player:IsA('Player') then error('Unable to cast value to Player', 2) end
    if receiverUserId == nil then error('Argument 2 missing or nil', 2) end
    if type(receiverUserId) ~= 'number' then error('Unable to cast value to int64', 2) end
    if amount == nil then error('Argument 3 missing or nil', 2) end
    if type(amount) ~= 'number' then error('Unable to cast value to int64', 2) end
    task.wait()
    return ''
end
M.CachePartOperationsAsync = function(self, operations)
    if operations == nil then error('Argument 1 missing or nil', 2) end
    if type(operations) ~= 'table' then error('Unable to cast value to Array', 2) end
    task.wait()
end
M.CanEditAssetAsync = function(self, content)
    if content == nil then error('Argument 1 missing or nil', 2) end
    if typeof(content) ~= 'Content' and type(content) ~= 'string' then error('Unable to cast value to Content', 2) end
    task.wait()
    return false
end
local function download(url)
    local token = __svc_url_begin(url)
    while true do
        local done, bytes, err = __svc_url_poll(token)
        if err then error(err, 0) end
        if done then return bytes end
        task.wait()
    end
end
M.CreateEditableImageFromDownloadAsync = function(self, url)
    if url == nil then error('Argument 1 missing or nil', 2) end
    if type(url) ~= 'string' then error('Unable to cast value to string', 2) end
    local image, ierr = __svc_image_from_bytes(download(url))
    if ierr then error(ierr, 0) end
    return image
end
M.CreatePlaceAsync = function(self, name, templatePlaceID, description)
    if name == nil then error('Argument 1 missing or nil', 2) end
    if type(name) ~= 'string' then error('Unable to cast value to string', 2) end
    if templatePlaceID == nil then error('Argument 2 missing or nil', 2) end
    if type(templatePlaceID) ~= 'number' then error('Unable to cast value to int64', 2) end
    if description == nil then error('Argument 3 missing or nil', 2) end
    if type(description) ~= 'string' then error('Unable to cast value to string', 2) end
    task.wait()
    error('CreatePlaceAsync is unavailable in this client', 0)
end
M.SavePlaceAsync = function(self, options)
    if options ~= nil and type(options) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    task.wait()
    error('SavePlaceAsync is unavailable in this client', 0)
end
local function generation_unavailable()
    task.wait()
    error('GenerationService: no generation backend is connected', 0)
end
M.GenerateMeshAsync = function(self, inputs, player, options, callback)
    if inputs == nil then error('Argument 1 missing or nil', 2) end
    if type(inputs) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    if player == nil then error('Argument 2 missing or nil', 2) end
    if typeof(player) ~= 'Instance' or not player:IsA('Player') then error('Unable to cast value to Player', 2) end
    if options == nil then error('Argument 3 missing or nil', 2) end
    if type(options) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    if callback ~= nil and type(callback) ~= 'function' then error('Unable to cast value to function', 2) end
    generation_unavailable()
end
M.GenerateModelAsync = function(self, inputs, schema, options)
    if inputs == nil then error('Argument 1 missing or nil', 2) end
    if type(inputs) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    if schema == nil then error('Argument 2 missing or nil', 2) end
    if type(schema) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    if options ~= nil and type(options) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    generation_unavailable()
end
M.InternalGenerateMeshAsync = function(self, inputs, userId, options, callback)
    if inputs == nil then error('Argument 1 missing or nil', 2) end
    if type(inputs) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    if userId == nil then error('Argument 2 missing or nil', 2) end
    if type(userId) ~= 'number' then error('Unable to cast value to int64', 2) end
    if options == nil then error('Argument 3 missing or nil', 2) end
    if type(options) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    if callback ~= nil and type(callback) ~= 'function' then error('Unable to cast value to function', 2) end
    generation_unavailable()
end
M.LoadModelFromUrlAsync = function(self, url)
    if url == nil then error('Argument 1 missing or nil', 2) end
    if type(url) ~= 'string' then error('Unable to cast value to string', 2) end
    local model, merr = __svc_model_from_glb(download(url))
    if merr then error(merr, 0) end
    return model
end
-- Live-client batch Asyncs: no backend in this client; validate, yield
-- once, then answer with the inert typed result.
M.ClientRequestDataAsync = function(self, player)
    if player == nil then error('Argument 1 missing or nil', 2) end
    if typeof(player) ~= 'Instance' or not player:IsA('Player') then error('Unable to cast value to Player', 2) end
    task.wait()
    return ''
end
M.ServerRequestDataAsync = function(self)
    task.wait()
    return ''
end
M.DumpToFileAsync = function(self, secondsToDelay, framesToDump)
    if secondsToDelay == nil then error('Argument 1 missing or nil', 2) end
    if type(secondsToDelay) ~= 'number' then error('Unable to cast value to int', 2) end
    if framesToDump == nil then error('Argument 2 missing or nil', 2) end
    if type(framesToDump) ~= 'number' then error('Unable to cast value to int', 2) end
    task.wait()
    return ''
end
M.HttpRequestAsync = function(self, options)
    if options == nil then error('Argument 1 missing or nil', 2) end
    if type(options) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    task.wait()
    return {}
end
M.CreateAssetAndWaitForAssetId = function(self, instances, operationId, creatorType, creatorId, assetType, name, description, expectedPrice, additionalParameters)
    if instances == nil then error('Argument 1 missing or nil', 2) end
    if type(instances) ~= 'table' then error('Unable to cast value to Array', 2) end
    if operationId == nil then error('Argument 2 missing or nil', 2) end
    if type(operationId) ~= 'string' then error('Unable to cast value to string', 2) end
    if creatorId == nil then error('Argument 4 missing or nil', 2) end
    if type(creatorId) ~= 'number' then error('Unable to cast value to int64', 2) end
    if assetType == nil then error('Argument 5 missing or nil', 2) end
    if type(assetType) ~= 'string' then error('Unable to cast value to string', 2) end
    if name == nil then error('Argument 6 missing or nil', 2) end
    if type(name) ~= 'string' then error('Unable to cast value to string', 2) end
    if description == nil then error('Argument 7 missing or nil', 2) end
    if type(description) ~= 'string' then error('Unable to cast value to string', 2) end
    if expectedPrice == nil then error('Argument 8 missing or nil', 2) end
    if type(expectedPrice) ~= 'number' then error('Unable to cast value to int', 2) end
    if additionalParameters ~= nil and type(additionalParameters) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    task.wait()
    return 0
end
M.CreateAssetOrAssetVersionAndPollAssetWithTelemetryAsync = function(self, serializedInstance, creatorType, creatorId, assetType, assetId, name, description, token, contentType, expectedPrice)
    if serializedInstance == nil then error('Argument 1 missing or nil', 2) end
    if type(serializedInstance) ~= 'string' then error('Unable to cast value to string', 2) end
    if creatorId == nil then error('Argument 3 missing or nil', 2) end
    if type(creatorId) ~= 'number' then error('Unable to cast value to int64', 2) end
    if assetType == nil then error('Argument 4 missing or nil', 2) end
    if type(assetType) ~= 'string' then error('Unable to cast value to string', 2) end
    if assetId == nil then error('Argument 5 missing or nil', 2) end
    if type(assetId) ~= 'number' then error('Unable to cast value to int64', 2) end
    if name == nil then error('Argument 6 missing or nil', 2) end
    if type(name) ~= 'string' then error('Unable to cast value to string', 2) end
    if description == nil then error('Argument 7 missing or nil', 2) end
    if type(description) ~= 'string' then error('Unable to cast value to string', 2) end
    if token == nil then error('Argument 8 missing or nil', 2) end
    if type(token) ~= 'string' then error('Unable to cast value to string', 2) end
    if contentType == nil then error('Argument 9 missing or nil', 2) end
    if type(contentType) ~= 'string' then error('Unable to cast value to string', 2) end
    if expectedPrice == nil then error('Argument 10 missing or nil', 2) end
    if type(expectedPrice) ~= 'number' then error('Unable to cast value to int', 2) end
    task.wait()
    return {}
end
M.CreateAssetOrAssetVersionAndPollAssetWithTelemetryAsyncWithAddParam = function(self, serializedInstance, publishInfo)
    if serializedInstance == nil then error('Argument 1 missing or nil', 2) end
    if type(serializedInstance) ~= 'string' then error('Unable to cast value to string', 2) end
    if publishInfo == nil then error('Argument 2 missing or nil', 2) end
    if type(publishInfo) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    task.wait()
    return {}
end
M.CreateAssetOrAssetVersionAndPollAssetWithTelemetryAsyncWithAddParamErrorJson = function(self, serializedInstance, publishInfo)
    if serializedInstance == nil then error('Argument 1 missing or nil', 2) end
    if type(serializedInstance) ~= 'string' then error('Unable to cast value to string', 2) end
    if publishInfo == nil then error('Argument 2 missing or nil', 2) end
    if type(publishInfo) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    task.wait()
    return {}
end
M.PublishCageMeshAsync = function(self, wrap, cageType)
    if wrap == nil then error('Argument 1 missing or nil', 2) end
    if typeof(wrap) ~= 'Instance' then error('Unable to cast value to Instance', 2) end
    task.wait()
    return ''
end
M.PublishDescendantAssetsAsync = function(self, instance)
    if instance == nil then error('Argument 1 missing or nil', 2) end
    if typeof(instance) ~= 'Instance' then error('Unable to cast value to Instance', 2) end
    task.wait()
    return false
end
M.ExecuteMultiplayerTestAsync = function(self, numPlayers, args)
    if numPlayers == nil then error('Argument 1 missing or nil', 2) end
    if type(numPlayers) ~= 'number' then error('Unable to cast value to int', 2) end
    task.wait()
    return nil
end
M.ExecutePlayModeAsync = function(self, args)
    task.wait()
    return nil
end
M.ExecuteRunModeAsync = function(self, args)
    task.wait()
    return nil
end
-- LoadedFileService.CompressImageAsync: the FilePicker's photo
-- compression (bytes/buffer, options) -> result dictionary, via the
-- __svc_compress_image host function (JPEG re-encode with the size
-- budget the options carry).
M.CompressImageAsync = function(self, bytes, options)
    if bytes == nil then error('Argument 1 missing or nil', 2) end
    if type(bytes) ~= 'string' and type(bytes) ~= 'buffer' then error('Unable to cast value to buffer', 2) end
    if options == nil then error('Argument 2 missing or nil', 2) end
    if type(options) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    task.wait()
    return __svc_compress_image(bytes, options)
end
-- UGCValidationService layered-clothing size: the deformed cage size is
-- the EditableMesh's own bounds (no deformation pass runs here).
M.GetLayeredClothingPostDeformationSizeAsync = function(self, accessory, mesh, size)
    if accessory == nil then error('Argument 1 missing or nil', 2) end
    if typeof(accessory) ~= 'Instance' or not accessory:IsA('Accessory') then error('Unable to cast value to Accessory', 2) end
    if mesh == nil then error('Argument 2 missing or nil', 2) end
    if typeof(mesh) ~= 'Instance' or not mesh:IsA('EditableMesh') then error('Unable to cast value to EditableMesh', 2) end
    if typeof(size) ~= 'Vector3' then error('Unable to cast value to Vector3', 2) end
    task.wait()
    local bounds = __svc_editable_mesh_bounds(mesh)
    if bounds == nil then return size end
    return Vector3.new(bounds.maxX - bounds.minX, bounds.maxY - bounds.minY, bounds.maxZ - bounds.minZ)
end
M.GetSerializedSizeExcludingCollisionAsync = function(self, instances)
    if instances == nil then error('Argument 1 missing or nil', 2) end
    if type(instances) ~= 'table' then error('Unable to cast value to Instances', 2) end
    task.wait()
    return 0
end
-- AssetQualityService summaries: no quality backend in this client, so
-- the (yielding) answer is the empty dictionary.
M.FetchAssetQualitySummaryFromJobIdV2Async = function(self, jobId, options)
    if jobId == nil then error('Argument 1 missing or nil', 2) end
    if type(jobId) ~= 'string' then error('Unable to cast value to string', 2) end
    if options ~= nil and type(options) ~= 'table' then error('Unable to cast value to Array', 2) end
    task.wait()
    return {}
end
M.FetchAssetQualitySummaryFromUrlAsync = function(self, url, format, options)
    if url == nil then error('Argument 1 missing or nil', 2) end
    if type(url) ~= 'string' then error('Unable to cast value to string', 2) end
    if format == nil then error('Argument 2 missing or nil', 2) end
    if type(format) ~= 'string' then error('Unable to cast value to string', 2) end
    if options ~= nil and type(options) ~= 'table' then error('Unable to cast value to Array', 2) end
    task.wait()
    return {}
end
-- GenerationService.ExportInstanceToGlbAsync: export the first MeshPart
-- in the subtree (multi-part instances export their first mesh only;
-- there is no multi-node GLB writer in this client yet).
M.ExportInstanceToGlbAsync = function(self, rootInstance, userId)
    if rootInstance == nil then error('Argument 1 missing or nil', 2) end
    if typeof(rootInstance) ~= 'Instance' then error('Unable to cast value to Instance', 2) end
    if userId == nil then error('Argument 2 missing or nil', 2) end
    if type(userId) ~= 'number' then error('Unable to cast value to int64', 2) end
    local part = rootInstance
    if not part:IsA('MeshPart') then
        part = rootInstance:FindFirstChildWhichIsA('MeshPart', true)
    end
    if not part then error('ExportInstanceToGlbAsync: no MeshPart in instance', 0) end
    task.wait()
    local bytes, err = __svc_mesh_glb_bytes(part)
    if err then error(err, 0) end
    return bytes
end
-- AssetImportService uploads: the internal asset-service upload endpoint
-- is not wired in this client (the Open Cloud assets API has a different
-- request shape); validate and yield like the Asyncs do, answering with
-- the empty tuple the inert path produced.
M.UploadAssetFromContentAsync = function(self, content, createAssetRequest)
    if content == nil then error('Argument 1 missing or nil', 2) end
    if type(content) ~= 'string' then error('Unable to cast value to string', 2) end
    if createAssetRequest == nil then error('Argument 2 missing or nil', 2) end
    if type(createAssetRequest) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    task.wait()
end
M.UploadAssetFromPathAsync = function(self, filepath, createAssetRequest, progressCallback)
    if filepath == nil then error('Argument 1 missing or nil', 2) end
    if type(filepath) ~= 'string' then error('Unable to cast value to string', 2) end
    if createAssetRequest == nil then error('Argument 2 missing or nil', 2) end
    if type(createAssetRequest) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    if progressCallback ~= nil and type(progressCallback) ~= 'function' then error('Unable to cast value to Function', 2) end
    task.wait()
end
M.UploadVersionedAssetFromContentAsync = function(self, content, createAssetRequest, assetId)
    if content == nil then error('Argument 1 missing or nil', 2) end
    if type(content) ~= 'string' then error('Unable to cast value to string', 2) end
    if createAssetRequest == nil then error('Argument 2 missing or nil', 2) end
    if type(createAssetRequest) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    if assetId == nil then error('Argument 3 missing or nil', 2) end
    if type(assetId) ~= 'number' then error('Unable to cast value to int64', 2) end
    task.wait()
end
M.UploadVersionedAssetFromPathAsync = function(self, filepath, createAssetRequest, assetId, progressCallback)
    if filepath == nil then error('Argument 1 missing or nil', 2) end
    if type(filepath) ~= 'string' then error('Unable to cast value to string', 2) end
    if createAssetRequest == nil then error('Argument 2 missing or nil', 2) end
    if type(createAssetRequest) ~= 'table' then error('Unable to cast value to Dictionary', 2) end
    if assetId == nil then error('Argument 3 missing or nil', 2) end
    if type(assetId) ~= 'number' then error('Unable to cast value to int64', 2) end
    if progressCallback ~= nil and type(progressCallback) ~= 'function' then error('Unable to cast value to Function', 2) end
    task.wait()
end
"#;

const HTTP_LUA: &str = r#"
local start, poll, internal_start = ...
local M = __rs_lua_methods
local function fail(m) error(m, 0) end
local function wait_for(id)
	while true do
		local r = table.pack(poll(id))
		if r.n > 0 then return table.unpack(r, 1, r.n) end
		task.wait()
	end
end
local function content_type(ct)
	local names = { [0] = "application/json", "application/xml", "application/x-www-form-urlencoded", "text/plain", "text/xml" }
	if ct == nil then return "application/json" end
	local v = if typeof(ct) == "EnumItem" then ct.Value else tonumber(ct)
	return names[v] or "application/json"
end
local function cast_name(v) return if type(v) == "number" then "double" elseif type(v) == "boolean" then "bool" else typeof(v) end
-- "HTTP 404 (Not Found)" over HTTP/1.1; HTTP/2 has no reason phrase: "HTTP 404".
local function status_error(status, msg)
	if msg == "" then return "HTTP " .. status end
	return "HTTP " .. status .. " (" .. msg .. ")"
end
-- (nil, nil: a plugin's permission prompt is up; ask again each frame.)
local function begin(self, method, url, h, body)
	while true do
		local id, err = start(self, method, url, h, body)
		if id or err then return id, err end
		task.wait()
	end
end
local function simple(self, method, url, body, ct, compress, headers)
	if headers ~= nil and type(headers) ~= "table" then fail("Unable to cast " .. cast_name(headers) .. " to Dictionary") end
	local h = {}
	if headers then for k, v in headers do h[k] = v end end
	if method == "POST" and h["Content-Type"] == nil then h["Content-Type"] = content_type(ct) end
	local id, err = begin(self, method, url, h, body)
	if not id then fail(err) end
	local okk, status, msg, _, resp = wait_for(id)
	if not okk then fail(status) end
	if status < 200 or status >= 300 then fail(status_error(status, msg)) end
	return resp
end
local function rbx_api_url(path)
	if type(path) ~= "string" then fail("Invalid URL") end
	if path:sub(1, 7) == "http://" or path:sub(1, 8) == "https://" then return path end
	if path:sub(1, 1) == "/" then path = path:sub(2) end
	-- The client's base URL (Roblox retired api.roblox.com: its name no
	-- longer resolves, and Studio has no reference to it).
	return "https://www.roblox.com/" .. path
end
local function rbx_api_req(method, url, body, ct, headers)
	local h = {}
	if type(headers) == "table" then for k, v in headers do h[k] = v end end
	if (method == "POST" or method == "PUT" or method == "PATCH") and h["Content-Type"] == nil then
		h["Content-Type"] = content_type(ct)
	end
	local id, err = internal_start(method, url, h, body)
	if not id then fail(err or "HttpError: ConnectFail") end
	local okk, status, msg, _, resp = wait_for(id)
	if not okk then fail(status) end
	if status < 200 or status >= 300 then fail(status_error(status, msg)) end
	return resp
end
local prev_get, prev_post, prev_req = M.GetAsync, M.PostAsync, M.RequestAsync
M.GetAsync = function(self, url, nocache, headers)
	if typeof(self) == "Instance" and self.ClassName == "HttpRbxApiService" then
		return rbx_api_req("GET", rbx_api_url(url), nil, nil, nil)
	end
	if typeof(self) ~= "Instance" or self.ClassName ~= "HttpService" then return prev_get(self, url, nocache, headers) end
	return simple(self, "GET", url, nil, nil, nil, headers)
end
M.GetAsyncFullUrl = function(self, url)
	return rbx_api_req("GET", tostring(url), nil, nil, nil)
end
M.PostAsync = function(self, url, data, ct, compress, headers)
	if typeof(self) == "Instance" and self.ClassName == "HttpRbxApiService" then
		-- HttpRbxApiService:PostAsync(apiUrlPath, data, priority, content_type, httpRequestType)
		return rbx_api_req("POST", rbx_api_url(url), tostring(data or ""), compress, nil)
	end
	if typeof(self) ~= "Instance" or self.ClassName ~= "HttpService" then return prev_post(self, url, data, ct, compress, headers) end
	if data == nil then fail("Argument 2 missing or nil") end
	-- (compress: Studio sends the body as it is, verified with httpbin.)
	return simple(self, "POST", url, tostring(data), ct, compress, headers)
end
M.PostAsyncFullUrl = function(self, url, data, priority, ct)
	return rbx_api_req("POST", tostring(url), tostring(data or ""), ct, nil)
end
M.RequestAsync = function(self, opts, priority, ct)
	if typeof(self) == "Instance" and self.ClassName == "HttpRbxApiService" then
		if type(opts) ~= "table" or type(opts.Url) ~= "string" then fail("Invalid request options") end
		local method = if opts.Method == nil then "GET" else tostring(opts.Method)
		return rbx_api_req(method, opts.Url, opts.Body, ct, opts.Headers)
	end
	if typeof(self) ~= "Instance" or self.ClassName ~= "HttpService" then return prev_req(self, opts) end
	if type(opts) ~= "table" then fail("Unable to cast " .. cast_name(opts) .. " to Dictionary") end
	if opts.Url == nil then fail("Invalid request options") end
	local method = if opts.Method == nil then "GET" else tostring(opts.Method)
	if opts.Body ~= nil and type(opts.Body) ~= "string" then fail("Invalid request options, Body should be a string") end
	if opts.Body ~= nil and (method == "GET" or method == "HEAD") then
		fail("Invalid request options, Body should be empty for 'GET' or 'HEAD' method")
	end
	local h = {}
	if opts.Headers then for k, v in opts.Headers do h[k] = v end end
	local id, err = begin(self, method, opts.Url, h, opts.Body)
	if not id then fail(err) end
	local okk, status, msg, headers, body = wait_for(id)
	if not okk then fail(status) end
	return { Success = status >= 200 and status < 300, StatusCode = status, StatusMessage = msg, Headers = headers, Body = body }
end
M.RequestLimitedAsync = function(self, opts)
	return M.RequestAsync(self, opts)
end
"#;

// ------------------------------------------------------------------ properties

pub fn prop_get(lua: &Lua, r: Ref, class: &str, key: &str) -> mlua::Result<Option<Value>> {
    let is = |b: &str| rustudio_core::doc::is_a(class, b);
    Ok(Some(match key {
        "Sandboxed" => Value::Boolean(matches!(world(lua)?.d().prop(r, "Sandboxed"), Some(Variant::Bool(true)))),
        // Not scriptable: Studio has no such member for scripts.
        "IsInSandbox" | "PredictionMode" if is("Instance") => {
            let full = world(lua)?.full_name(r);
            return Err(rt_err(format!("{key} is not a valid member of {class} \"{full}\"")));
        }
        // File-backed Studio sessions have no deployed server region.
        "ServerRegion" if class == "DataModel" => s(lua, "")?,
        "GearGenreSetting" if class == "DataModel" => enum_val(lua, "GearGenreSetting", 0)?,
        "ClientGitHash" if class == "RunService" => s(lua, "000000")?,
        "ClientFeatures" | "ServerFeatures" if class == "AvatarChatService" => Value::Integer(0),
        "ClientFeaturesInitialized" if class == "AvatarChatService" => Value::Boolean(true),
        "Active" if class == "VideoCaptureService" => Value::Boolean(false),
        "CameraID" if class == "VideoCaptureService" => s(lua, "")?,
        "VideoCaptureEnabled" if class == "GameSettings" => Value::Boolean(false),
        "Version" if class == "CoreGui" => Value::Integer(2),
        "FrameNumber" if class == "RunService" => return Err(capability("read", key, "InternalTest")),
        // Plugins and the command bar read it (measured in Studio: Stopped in
        // the edit DataModel, Running in Play / Run).
        "RunState" if class == "RunService" => {
            if crate::runtime::security::current(lua) == crate::runtime::security::GAME {
                return Err(capability("read", key, "PluginOrOpenCloud"));
            }
            let running = world(lua)?.mode != RunMode::Edit;
            match crate::ltypes::LEnumItem::from_name("RunState", if running { "Running" } else { "Stopped" }) {
                Some(item) => crate::ltypes::enum_value(lua, item)?,
                None => Value::Nil,
            }
        }
        "SelectionThickness" if class == "Selection" => Value::Number(0.02f32 as f64),
        "FullPath" if class == "Logger" => {
            let p = state(lua)?.logger_paths.get(&r).cloned();
            s(lua, p.unwrap_or_else(|| world(lua).map(|w| w.d().dom.get_by_ref(r).map(|i| i.name.clone()).unwrap_or_default()).unwrap_or_default()))?
        }
        // UserSettings().GameSettings: its UserGameSettings.
        "GameSettings" if class == "UserSettings" => {
            let c = {
                let w = world(lua)?;
                let d = w.d();
                d.dom.get_by_ref(r).and_then(|i| {
                    i.children().iter().copied().find(|c| d.class_of(*c).is_some_and(|k| k == "UserGameSettings"))
                })
            };
            match c {
                Some(c) => crate::runtime::inst_value(lua, c)?,
                None => Value::Nil,
            }
        }
        // UserSettings():GetService("UserGameSettings"): the values live in
        // library.luau's table, which the engine reads (RotationType, the
        // game menu's sliders).
        _ if class == "UserGameSettings" => match ugs(lua)?.raw_get::<Value>(key)? {
            Value::Nil => return Ok(None),
            v => v,
        },
        // settings().Studio / Physics / Rendering / Network / Diagnostics:
        // the Studio Settings dialog's values (src/studio_settings.rs).
        // settings().Studio.Theme: the StudioTheme object (GetColor) of the
        // chosen theme (src/plugin_host/api_theme.rs).
        "Theme" if class == "Studio" => super::theme_get(lua)?,
        _ if crate::runtime::domains::settings_host::is_item_class(class) => {
            match crate::runtime::domains::settings_host::lua_get(lua, class, key)? {
                Some(v) => v,
                None => return Ok(None),
            }
        }
        "ConnectionState" if class == "WebSocketClient" => {
            // Enum.WebSocketState: Connecting 0, Open 1, Closing 2, Closed 3
            // (a failed stream has ended: Closed).
            let v = state(lua)?.streams.0.get(&r).map(|o| if o.state == 2 { 3 } else { o.state }).unwrap_or(3);
            enum_val(lua, "WebSocketState", v)?
        }
        "ConnectionState" if class == "WebStreamClient" => {
            let v = state(lua)?.streams.0.get(&r).map(|o| o.state).unwrap_or(3);
            enum_val(lua, "WebStreamClientState", v)?
        }
        "SchedulerDutyCycle" | "SchedulerRate" if class == "TaskScheduler" => Value::Number(0.0),
        "ThreadPoolSize" if class == "TaskScheduler" => Value::Integer(
            std::thread::available_parallelism().map(|n| n.get() as i64).unwrap_or(1),
        ),
        _ if class == "Stats" => match stats_prop(lua, key)? {
            Some(v) => v,
            None => return Ok(None),
        },
        "IsLuobuServer" | "LuobuWhitelisted" if class == "PolicyService" => {
            match crate::ltypes::LEnumItem::from_name("TriStateBoolean", "False") {
                Some(item) => crate::ltypes::enum_value(lua, item)?,
                None => Value::Boolean(false),
            }
        }
        "IsCaptureModeForReport" if class == "SafetyService" => Value::Boolean(false),
        "HasActiveUser" if class == "ThirdPartyUserService" => Value::Boolean(false),
        "FriendCommunicationRestrictionStatus" | "VoiceChatRestrictionStatus" if class == "ThirdPartyUserService" => {
            match crate::ltypes::LEnumItem::from_name("ChatRestrictionStatus", "NotRestricted") {
                Some(item) => crate::ltypes::enum_value(lua, item)?,
                None => Value::Nil,
            }
        }
        "IsConnected" | "IsLuaChatEnabled" | "IsLuaGameDetailsEnabled" if class == "NotificationService" => {
            Value::Boolean(false)
        }
        "SelectedTheme" if class == "NotificationService" => s(lua, "Dark")?,
        _ => return Ok(None),
    }))
}

/// library.luau's UserGameSettings values (`__rs_user_game_settings`).
fn ugs(lua: &Lua) -> mlua::Result<mlua::Table> {
    lua.named_registry_value("rs_user_game_settings")
}

/// `(InstanceCount, PrimitivesCount)`, cached by `(doc_id, tree_revision)`:
/// both counts are pure functions of the tree shape, so repeated Stats reads
/// between structural changes are O(1) instead of a full DataModel walk.
fn stats_counts(lua: &Lua) -> mlua::Result<(i64, i64)> {
    let (doc_id, tree_rev) = {
        let w = world(lua)?;
        let d = w.d();
        (d.id, d.tree_revision)
    };
    if let Some(s) = lua.app_data_ref::<State>() {
        if let Some((key, counts)) = s.stats_counts {
            if key == (doc_id, tree_rev) {
                return Ok(counts);
            }
        }
    }
    let counts = {
        let w = world(lua)?;
        let d = w.d();
        let instance_count = d.dom.descendants_of(d.dom.root_ref()).count() as i64;
        let primitives_count = d
            .workspace()
            .map(|ws| {
                d.dom
                    .descendants_of(ws)
                    .filter(|i| rustudio_core::doc::is_a(&i.class, "BasePart"))
                    .count() as i64
            })
            .unwrap_or(0);
        (instance_count, primitives_count)
    };
    if let Some(mut s) = lua.app_data_mut::<State>() {
        s.stats_counts = Some(((doc_id, tree_rev), counts));
    }
    Ok(counts)
}

/// Moving BaseParts under Workspace, counted from the physics velocity map
/// (only parts with a recorded velocity are candidates) instead of scanning
/// every BasePart in the place.
fn moving_primitives_count(lua: &Lua) -> mlua::Result<i64> {
    let w = world(lua)?;
    let d = w.d();
    let Some(ws) = d.workspace() else { return Ok(0) };
    let n = w
        .velocities
        .iter()
        .filter(|(r, v)| {
            v.length_squared() > 1e-6
                && d.dom.get_by_ref(**r).is_some_and(|i| rustudio_core::doc::is_a(&i.class, "BasePart"))
                && d.is_ancestor(ws, **r)
        })
        .count();
    Ok(n as i64)
}

fn stats_prop(lua: &Lua, key: &str) -> mlua::Result<Option<Value>> {
    let st = |f: fn(&State) -> f64| -> mlua::Result<f64> { Ok(state(lua).map(|s| f(&s)).unwrap_or(0.0)) };
    Ok(Some(match key {
        "InstanceCount" => Value::Integer(stats_counts(lua)?.0),
        "PrimitivesCount" => Value::Integer(stats_counts(lua)?.1),
        "MovingPrimitivesCount" => Value::Integer(moving_primitives_count(lua)?),
        "ContactsCount" => Value::Integer(perf::contacts(world(lua)?.d().id) as i64),
        "MemoryTrackingEnabled" => Value::Boolean(true),
        "FrameTime" => Value::Number(st(|s| s.frame_time)?),
        "HeartbeatTime" => Value::Number(st(|s| s.heartbeat_time)?),
        "HeartbeatTimeMs" => Value::Number(st(|s| s.heartbeat_time)? * 1000.0),
        "PhysicsStepTime" => Value::Number(st(|s| s.physics_step)?),
        "PhysicsStepTimeMs" => Value::Number(st(|s| s.physics_step)? * 1000.0),
        // What crosses between the session's server and client DataModels
        // (replication and remotes), in Roblox wire-size terms (perf).
        "DataReceiveKbps" | "DataSendKbps" | "PhysicsReceiveKbps" | "PhysicsSendKbps" => {
            let server = world(lua)?.side == Side::Server;
            let to_client = matches!((key, server), ("DataSendKbps" | "PhysicsSendKbps", true) | ("DataReceiveKbps" | "PhysicsReceiveKbps", false));
            let physics = key.starts_with("Physics");
            Value::Number(perf::kbps(to_client, physics))
        }
        // The renderer draws the client's view: a server (Run, or Play's
        // server side) has nothing drawn, as in Studio's Run test.
        _ if key.starts_with("Render") || key.ends_with("Count") => {
            if world(lua)?.side != Side::Client {
                return Ok(Some(if key.ends_with("Count") { Value::Integer(0) } else { Value::Number(0.0) }));
            }
            let f = perf::frame();
            match key {
                "RenderCPUFrameTime" => Value::Number(f.cpu_s),
                "RenderGPUFrameTime" => Value::Number(f.gpu_s),
                "SceneDrawcallCount" => Value::Integer(f.n[0] as i64),
                "SceneTriangleCount" => Value::Integer(f.n[1] as i64),
                "ShadowsDrawcallCount" => Value::Integer(f.n[2] as i64),
                "ShadowsTriangleCount" => Value::Integer(f.n[3] as i64),
                "UI2DDrawcallCount" => Value::Integer(f.n[4] as i64),
                "UI2DTriangleCount" => Value::Integer(f.n[5] as i64),
                "UI3DDrawcallCount" => Value::Integer(f.n[6] as i64),
                "UI3DTriangleCount" => Value::Integer(f.n[7] as i64),
                _ => return Ok(None),
            }
        }
        _ => return Ok(None),
    }))
}

/// Engine counters Stats reads, fed by the renderer, the GUI passes,
/// physics and replication (one call each; see services.md). The counters
/// themselves are in core (`bench::perf`) so the renderer and physics can
/// reach them; the network ones stay here, where the runtime is.
pub mod perf {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::Mutex;
    use std::time::Instant;

    use rbx_dom_weak::types::Variant;

    pub use rustudio_core::bench::perf::{
        contacts, draw, end_frame, frame, set_contacts, Frame, SCENE, SHADOW, UI2D, UI3D,
    };

    // --------------------------------------------------------- network

    /// (when, bytes) sent in each direction: [to client data, to client
    /// physics, to server data, to server physics].
    static NET: Mutex<[VecDeque<(Instant, u64)>; 4]> =
        Mutex::new([VecDeque::new(), VecDeque::new(), VecDeque::new(), VecDeque::new()]);
    static NET_TOTAL: AtomicU64 = AtomicU64::new(0);

    pub fn net(to_client: bool, physics: bool, bytes: u64) {
        if bytes == 0 {
            return;
        }
        NET_TOTAL.fetch_add(bytes, Relaxed);
        if rustudio_core::profiler::active() {
            use rustudio_core::profiler::{rate, Cat, Unit};
            let name = match (to_client, physics) {
                (true, false) => "replication to client",
                (true, true) => "physics to client",
                (false, false) => "replication to server",
                (false, true) => "physics to server",
            };
            rate(name, Cat::Network, Unit::BytesPerSec, bytes as f64);
        }
        let i = (!to_client as usize) * 2 + physics as usize;
        if let Ok(mut q) = NET.lock() {
            let now = Instant::now();
            q[i].push_back((now, bytes));
            while q[i].front().is_some_and(|(t, _)| now.duration_since(*t).as_secs_f64() > 1.0) {
                q[i].pop_front();
            }
        }
    }

    /// Kilobits per second over the last second.
    pub fn kbps(to_client: bool, physics: bool) -> f64 {
        let i = (!to_client as usize) * 2 + physics as usize;
        let Ok(q) = NET.lock() else { return 0.0 };
        let now = Instant::now();
        let bytes: u64 = q[i].iter().filter(|(t, _)| now.duration_since(*t).as_secs_f64() <= 1.0).map(|e| e.1).sum();
        bytes as f64 * 8.0 / 1000.0
    }

    /// A property value's size on Roblox's wire (estimated: the value's own
    /// encoding, no compression).
    pub fn value_bytes(v: &Variant) -> u64 {
        match v {
            Variant::Bool(_) => 1,
            Variant::Int32(_) | Variant::Float32(_) | Variant::Ref(_) => 4,
            Variant::Int64(_) | Variant::Float64(_) | Variant::UDim(_) | Variant::Vector2(_) => 8,
            Variant::String(s) => s.len() as u64 + 2,
            Variant::BinaryString(b) => AsRef::<[u8]>::as_ref(b).len() as u64 + 4,
            Variant::Content(c) => c.as_uri().map_or(0, |u| u.len() as u64) + 2,
            Variant::ContentId(c) => c.as_str().len() as u64 + 2,
            Variant::Vector3(_) | Variant::Color3(_) => 12,
            Variant::Ray(_) => 24,
            Variant::Color3uint8(_) => 3,
            Variant::BrickColor(_) | Variant::Enum(_) => 2,
            Variant::UDim2(_) | Variant::Rect(_) => 16,
            Variant::CFrame(_) => 13,
            Variant::NumberSequence(s) => s.keypoints.len() as u64 * 12 + 4,
            Variant::ColorSequence(s) => s.keypoints.len() as u64 * 16 + 4,
            Variant::Tags(t) => t.iter().map(|x| x.len() as u64 + 1).sum::<u64>() + 2,
            Variant::Attributes(a) => a.iter().map(|(k, v)| k.len() as u64 + 2 + value_bytes(v)).sum::<u64>() + 4,
            _ => 8,
        }
    }

    fn xfer_bytes(x: &crate::runtime::Xfer) -> u64 {
        use crate::runtime::Xfer as X;
        match x {
            X::Nil => 1,
            X::Bool(_) => 2,
            X::Num(_) => 9,
            X::Str(s) => s.len() as u64 + 3,
            X::Buffer(b) => b.len() as u64 + 5,
            X::Table(t) => 3 + t.iter().map(|(k, v)| xfer_bytes(k) + xfer_bytes(v)).sum::<u64>(),
            X::Inst(_) => 5,
            X::V3(_) => 13,
            X::V2(_) => 9,
            X::Ray(_) => 25, // type tag + origin and direction (6 f32s)
            X::CF(_) => 14,
            X::C3(_) => 13,
            X::Brick(_) | X::EnumItem(_) => 5,
            X::UDim(_) => 9,
            X::UDim2(_) => 17,
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn ray_transfer_counts_type_and_six_floats() {
            let ray = crate::ltypes::LRay { origin: glam::Vec3::ZERO, direction: glam::Vec3::Y };
            assert_eq!(super::xfer_bytes(&crate::runtime::Xfer::Ray(ray)), 25);
            let property = rbx_dom_weak::types::Ray::new(
                rbx_dom_weak::types::Vector3::new(0.0, 0.0, 0.0),
                rbx_dom_weak::types::Vector3::new(0.0, 1.0, 0.0),
            );
            assert_eq!(super::value_bytes(&rbx_dom_weak::types::Variant::Ray(property)), 24);
        }
    }

    /// Remote calls crossing between the session's DataModels: the remote's
    /// id, the call kind and each argument.
    pub fn remotes(to_client: bool, msgs: &[crate::runtime::RemoteMsg]) {
        let bytes: u64 = msgs.iter().map(|m| 6 + m.args.iter().map(xfer_bytes).sum::<u64>()).sum();
        net(to_client, false, bytes);
    }

    /// One replicated change: instance id + property id + value.
    pub fn prop_bytes(v: &Variant) -> u64 {
        6 + value_bytes(v)
    }
}

pub fn newindex(lua: &Lua, r: Ref, class: &str, key: &str, value: &Value) -> mlua::Result<bool> {
    match key {
        "ServerRegion" if class == "DataModel" => {
            Err(rt_err("Unable to assign property ServerRegion. Property is read only"))
        }
        "Sandboxed" if rustudio_core::doc::is_a(class, "Instance") => {
            let b = match value {
                Value::Boolean(b) => *b,
                Value::Nil => false,
                v => return Err(rt_err(format!("Unable to assign property Sandboxed. bool expected, got {}", v.type_name()))),
            };
            world(lua)?.dm().dom.get_by_ref_mut(r).map(|i| {
                i.properties.insert("Sandboxed".into(), Variant::Bool(b));
            });
            Ok(true)
        }
        // settings().Studio.Theme = a StudioTheme (GetAvailableThemes'):
        // Changed + ThemeChanged when it changes the theme.
        "Theme" if class == "Studio" => {
            if super::theme_set(lua, value)? {
                let mut w = world(lua)?;
                w.fire(r, "Changed", vec![Value::String(lua.create_string(key)?)]);
                w.fire(r, "Changed:Theme", vec![]);
                w.fire(r, "ThemeChanged", vec![]);
                drop(w);
                super::theme_note(lua);
            }
            Ok(true)
        }
        // The Studio Settings store (see prop_get): Changed fires as for any
        // property; the identity check already ran.
        _ if crate::runtime::domains::settings_host::is_item_class(class) => {
            match crate::runtime::domains::settings_host::lua_set(class, key, value)? {
                Some(changed) => {
                    if changed {
                        let mut w = world(lua)?;
                        w.fire(r, "Changed", vec![Value::String(lua.create_string(key)?)]);
                        w.fire(r, &format!("Changed:{key}"), vec![]);
                        if class == "Studio" && key == "Theme" {
                            w.fire(r, "ThemeChanged", vec![]);
                            drop(w);
                            super::theme_note(lua);
                        }
                    }
                    Ok(true)
                }
                None => Ok(false),
            }
        }
        // Kept in library.luau's table (see prop_get); the normal write
        // follows (type check, Changed).
        _ if class == "UserGameSettings" => {
            if key == "SavedQualityLevel" {
                crate::runtime::security::check_set_quality(lua)?;
            }
            let t = ugs(lua)?;
            if !t.raw_get::<Value>(key)?.is_nil() {
                let mut a = MultiValue::new();
                a.push_back(Value::Nil);
                a.push_back(value.clone());
                let v = match t.raw_get::<Value>(key)? {
                    Value::UserData(u) => match u.borrow::<crate::ltypes::LEnumItem>().map(|e| e.enum_type.clone()) {
                        Ok(en) => enum_val(lua, &en, enum_arg(&a, 1, &en)?)?,
                        Err(_) => value.clone(),
                    },
                    _ => value.clone(),
                };
                // RobloxScript members (MasterVolume, CameraYInverted…): the
                // reflection database lists them as unscriptable, so the
                // normal write would refuse them as read-only. The identity
                // check already passed; finish the write here.
                let prev = t.raw_get::<Value>(key)?;
                let changed = prev != v;
                let secured = crate::runtime::security::member_write_secured(class, key);
                if secured || matches!(
                    key,
                    "PerformanceStatsVisible" | "Fullscreen" | "ReducedMotion"
                        | "PreferredTransparency" | "PreferredTextSize"
                        | "ComputerCameraMovementMode" | "ComputerMovementMode"
                        | "ControlMode" | "UiNavigationKeyBindEnabled"
                        | "MouseSensitivity" | "MouseSensitivityFirstPerson"
                        | "MouseSensitivityThirdPerson" | "OnScreenProfilerEnabled"
                        | "MicroProfilerWebServerEnabled" | "HapticStrength"
                        | "ChatTranslationEnabled" | "PeoplePageLayout"
                ) {
                    t.raw_set(key, v.clone())?;
                    if changed {
                        sync_ugs_side_effects(lua, r, key, &v)?;
                        persist_ugs_prop(key, &v);
                        let mut w = world(lua)?;
                        w.fire(r, "Changed", vec![Value::String(lua.create_string(key)?)]);
                        w.fire(r, &format!("Changed:{key}"), vec![]);
                    }
                    return Ok(true);
                }
                t.raw_set(key, v.clone())?;
                if changed {
                    sync_ugs_side_effects(lua, r, key, &v)?;
                    persist_ugs_prop(key, &v);
                }
            }
            Ok(false)
        }
        "Source" if class == "CustomEventReceiver" => {
            let new = opt_inst(value);
            if new.is_none() && !matches!(value, Value::Nil) {
                return Err(rt_err("Unable to assign property Source. Object expected"));
            }
            let old = match world(lua)?.d().prop(r, "Source") {
                Some(Variant::Ref(o)) if !o.is_none() => Some(o),
                _ => None,
            };
            if old == new {
                return Ok(true);
            }
            world(lua)?.dm().dom.get_by_ref_mut(r).map(|i| {
                i.properties.insert("Source".into(), Variant::Ref(new.unwrap_or_else(Ref::none)));
            });
            {
                let mut st = state(lua)?;
                if let Some(o) = old {
                    if let Some(v) = st.receivers.get_mut(&o) {
                        v.retain(|x| *x != r);
                    }
                }
                if let Some(n) = new {
                    st.receivers.entry(n).or_default().push(r);
                }
            }
            let me = inst_value(lua, r)?;
            if let Some(o) = old {
                let ov = inst_value(lua, o)?;
                let mut w = world(lua)?;
                w.fire(o, "ReceiverDisconnected", vec![me.clone()]);
                w.fire(r, "EventDisconnected", vec![ov]);
            }
            if let Some(n) = new {
                let nv = inst_value(lua, n)?;
                let mut w = world(lua)?;
                w.fire(n, "ReceiverConnected", vec![me.clone()]);
                w.fire(r, "EventConnected", vec![nv]);
            }
            world(lua)?.fire(r, "Changed", vec![Value::String(lua.create_string("Source")?)]);
            Ok(true)
        }
        // Any Lighting property change: LightingChanged(skyboxChanged = false)
        // (Studio: Ambient = … fires it with false), then the normal write.
        _ if class == "Lighting" && !matches!(key, "Name" | "Parent" | "Archivable") => {
            world(lua)?.fire(r, "LightingChanged", vec![Value::Boolean(false)]);
            Ok(false)
        }
        _ => Ok(false),
    }
}

pub fn write_acts(class: &str, key: &str) -> bool {
    matches!((class, key), ("CustomEventReceiver", "Source")) || class == "UserGameSettings"
        || crate::runtime::domains::settings_host::is_item_class(class)
        || key == "Sandboxed"
}

// ------------------------------------------------------------------ install / step

pub fn install(lua: &Lua) -> mlua::Result<()> {
    lua.set_app_data(State::default());
    let rs = lua.create_table()?;
    rs.set(
        "fire_sync",
        lua.create_function(|lua, args: MultiValue| {
            let mut it = args.into_iter();
            let r = it.next().and_then(|v| opt_inst(&v)).ok_or_else(|| rt_err("fire_sync: Instance expected"))?;
            let name: String = match it.next() {
                Some(Value::String(s)) => s.to_str()?.to_string(),
                _ => return Err(rt_err("fire_sync: event name expected")),
            };
            fire_sync(lua, r, &name, it.collect());
            Ok(())
        })?,
    )?;
    rs.set(
        "fire",
        lua.create_function(|lua, args: MultiValue| {
            let mut it = args.into_iter();
            let r = it.next().and_then(|v| opt_inst(&v)).ok_or_else(|| rt_err("fire: Instance expected"))?;
            let name: String = match it.next() {
                Some(Value::String(s)) => s.to_str()?.to_string(),
                _ => return Err(rt_err("fire: event name expected")),
            };
            world(lua)?.fire(r, &name, it.collect());
            Ok(())
        })?,
    )?;
    rs.set(
        "output",
        lua.create_function(|lua, (level, text): (String, String)| {
            use rustudio_core::log::Level;
            let mark = STACK_MARK;
            let (lv, t) = match level.as_str() {
                "warn" => (Level::Warn, text),
                "error" => (Level::Error, text),
                "info" => (Level::Info, format!("{mark}{text}")),
                _ => (Level::Info, format!("{text}  —  ")),
            };
            emit(lua, lv, t)
        })?,
    )?;
    rs.set(
        "create_logger",
        lua.create_function(|lua, (name, path): (String, String)| {
            let r = ext::create_any(lua, "Logger")?;
            if let Some(i) = world(lua)?.dm().dom.get_by_ref_mut(r) {
                i.name = name;
            }
            state(lua)?.logger_paths.insert(r, path);
            inst_value(lua, r)
        })?,
    )?;
    rs.set(
        "member",
        lua.create_function(|_, (class, name): (String, String)| {
            let Some(api) = rustudio_core::api::get() else { return Ok((None, false)) };
            Ok(match api.lookup(&class, &name) {
                Some((_, m)) => (Some(match m.kind {
                    rustudio_core::api::Kind::Property => "Property",
                    rustudio_core::api::Kind::Function => "Function",
                    rustudio_core::api::Kind::Event => "Event",
                    rustudio_core::api::Kind::Callback => "Callback",
                }), m.read_only),
                None => (None, false),
            })
        })?,
    )?;
    rs.set(
        "hook_sim",
        lua.create_function(|lua, ()| {
            state(lua)?.sim_hooked = true;
            Ok(())
        })?,
    )?;
    rs.set(
        "frame_dt",
        lua.create_function(|lua, ()| {
            let ft = state(lua)?.frame_time;
            Ok(if ft > 0.0 { ft.min(1.0 / 15.0) } else { 1.0 / 60.0 })
        })?,
    )?;
    rs.set(
        "exp_launch",
        lua.create_function(|lua, attempt: Value| {
            // ExperienceService.LaunchExperience(attempt): LuaApp's play
            // button. Record the place id for the host to join; the
            // attempt table also carries joinAttemptId etc. we do not use.
            if let Value::Table(t) = &attempt {
                for key in ["placeId", "PlaceId"] {
                    let v: Value = t.get(key).unwrap_or(Value::Nil);
                    let id = match &v {
                        Value::Number(n) => Some(*n as u64),
                        Value::Integer(i) => Some(*i as u64),
                        Value::String(s) => s.to_str().ok().and_then(|s| s.parse::<u64>().ok()),
                        _ => None,
                    };
                    if let Some(id) = id.filter(|id| *id > 0) {
                        state(lua)?.exp_launches.push(id);
                        break;
                    }
                }
            }
            Ok(())
        })?,
    )?;
    let start = lua.create_function(http_start)?;
    let internal_start = crate::cmeta::wrap(lua, lua.create_function(http_internal_start)?, false)?;
    let poll = crate::cmeta::wrap(lua, lua.create_function(http_poll)?, false)?;
    rs.set("http_internal_start", internal_start.clone())?;
    rs.set("http_poll", poll.clone())?;
    rs.set("http_debug", std::env::var_os("RUSTUDIO_HTTP_DEBUG").is_some())?;
    let m: Table = lua
        .load(include_str!("services.luau"))
        .set_name("=rustudio.services")
        .call(rs.clone())?;
    lua.set_named_registry_value("svc_impl", m)?;
    core_members::install(lua, &rs)?;
    lua.load(HTTP_LUA)
        .set_name("=rustudio.services.http")
        .call::<()>((start, poll, internal_start))?;
    let ser = lua.create_function(serialize)?;
    let deser = lua.create_function(deserialize)?;
    lua.load(SER_LUA).set_name("=rustudio.services.serialization").call::<()>((ser, deser))?;
    glb::install(lua)?;
    lua.load(SVC_EXTRA_LUA).set_name("=rustudio.services.extra").exec()?;
    hydrate_persisted_ugs(lua)?;
    Ok(())
}

/// Side effects when a UserGameSettings property changes (audio volume,
/// dedicated change signals, and mirrored GuiService accessibility properties).
fn sync_ugs_side_effects(lua: &Lua, r: Ref, key: &str, v: &Value) -> mlua::Result<()> {
    match key {
        "MasterVolume" => {
            if let Value::Number(n) = v {
                crate::audio::set_master_global(*n as f32);
            } else if let Value::Integer(n) = v {
                crate::audio::set_master_global(*n as f32);
            }
        }
        "PerformanceStatsVisible" => {
            let on = matches!(v, Value::Boolean(true));
            world(lua)?.fire(r, "PerformanceStatsVisibleChanged", vec![Value::Boolean(on)]);
        }
        "Fullscreen" => {
            let on = matches!(v, Value::Boolean(true));
            crate::gui::share().fullscreen_req = Some(on);
            world(lua)?.fire(r, "FullscreenChanged", vec![Value::Boolean(on)]);
        }
        "OnScreenProfilerEnabled" => {
            let on = matches!(v, Value::Boolean(true));
            crate::gui::share().microprofiler_req = Some(on);
        }
        "UiNavigationKeyBindEnabled" => {
            let on = matches!(v, Value::Boolean(true));
            crate::gui::share().ui_nav_toggle_disabled = !on;
        }
        "SavedQualityLevel" => {
            let level = match v {
                Value::UserData(u) => u.borrow::<crate::ltypes::LEnumItem>().ok().map(|e| e.value as u8),
                Value::Integer(i) => Some((*i).clamp(0, 10) as u8),
                Value::Number(f) => Some((*f as i64).clamp(0, 10) as u8),
                _ => None,
            };
            if let Some(level) = level {
                crate::gui::share().saved_quality = Some(level.min(10));
            }
        }
        "ReducedMotion" | "PreferredTransparency" | "PreferredTextSize" => {
            let gs_prop = if key == "ReducedMotion" { "ReducedMotionEnabled" } else { key };
            let gs_ref = {
                let w = world(lua)?;
                let d = w.d();
                d.dom
                    .get_by_ref(d.dom.root_ref())
                    .and_then(|root| {
                        root.children()
                            .iter()
                            .copied()
                            .find(|c| d.class_of(*c).is_some_and(|k| k == "GuiService"))
                    })
            };
            if let Some(gs) = gs_ref {
                let mut w = world(lua)?;
                w.fire(gs, "Changed", vec![Value::String(lua.create_string(gs_prop)?)]);
                w.fire(gs, &format!("Changed:{gs_prop}"), vec![]);
            }
        }
        _ => {}
    }
    Ok(())
}

static KEEP_UGS_PERSIST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Enable disk persistence of UserGameSettings (`user-game-settings.json`) for
/// interactive Play sessions (`Game::keep_game_settings`).
pub fn set_keep_game_settings(on: bool) {
    KEEP_UGS_PERSIST.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn ugs_settings_path() -> Option<std::path::PathBuf> {
    if cfg!(test) || std::env::var_os("RUSTUDIO_DETERMINISTIC").is_some() {
        return None;
    }
    if let Ok(p) = std::env::var("RUSTUDIO_GAME_SETTINGS_FILE") {
        if !p.is_empty() {
            return Some(std::path::PathBuf::from(p));
        }
    }
    if !KEEP_UGS_PERSIST.load(std::sync::atomic::Ordering::Relaxed)
        || std::env::var_os("RUSTUDIO_NO_SETTINGS_SAVE").is_some()
    {
        return None;
    }
    Some(rustudio_core::paths::config().join("rustudio/user-game-settings.json"))
}

/// UserGameSettings the escape menu saves across Play sessions. MasterVolume,
/// MouseSensitivity and CameraYInverted are owned by `game-settings.json`
/// (rustudio_core::game_settings, applied at Play start): writes of those go
/// there (`persist_shared_setting`) so both menus share one store and the
/// value a person last chose is the one the next Play loads.
const PERSISTED_UGS_KEYS: &[&str] = &[
    "ControlMode",
    "ComputerCameraMovementMode",
    "ComputerMovementMode",
    "SavedQualityLevel",
    "PerformanceStatsVisible",
    "ReducedMotion",
    "PreferredTransparency",
    "PreferredTextSize",
    "UiNavigationKeyBindEnabled",
    "ChatTranslationEnabled",
    "PeoplePageLayout",
];

fn persist_shared_setting(key: &str, v: &Value) -> bool {
    let num = match v {
        Value::Number(f) if f.is_finite() => Some(*f),
        Value::Integer(i) => Some(*i as f64),
        _ => None,
    };
    match key {
        "MasterVolume" => {
            if let Some(f) = num {
                rustudio_core::game_settings::update(|s| s.volume = Some(f as f32));
            }
        }
        "MouseSensitivity" => {
            if let Some(f) = num {
                rustudio_core::game_settings::update(|s| s.sensitivity = Some(f));
            }
        }
        "CameraYInverted" => {
            if let Value::Boolean(b) = v {
                rustudio_core::game_settings::update(|s| s.inverted = Some(*b));
            }
        }
        _ => return false,
    }
    true
}

fn persist_ugs_prop(key: &str, v: &Value) {
    if matches!(key, "MasterVolume" | "MouseSensitivity" | "CameraYInverted") {
        if ugs_settings_path().is_some() {
            persist_shared_setting(key, v);
        }
        return;
    }
    if !PERSISTED_UGS_KEYS.contains(&key) {
        return;
    }
    let Some(path) = ugs_settings_path() else { return };
    let json_val = match v {
        Value::Boolean(b) => serde_json::Value::Bool(*b),
        Value::Integer(i) => serde_json::json!(i),
        Value::Number(f) if f.is_finite() => serde_json::json!(f),
        Value::String(s) => match s.to_str() {
            Ok(st) => serde_json::Value::String(st.to_string()),
            Err(_) => return,
        },
        Value::UserData(u) => match u.borrow::<crate::ltypes::LEnumItem>() {
            Ok(e) => serde_json::json!({ "enum": e.enum_type, "value": e.value }),
            Err(_) => return,
        },
        _ => return,
    };
    let mut map = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&s).ok())
        .unwrap_or_default();
    map.insert(key.to_string(), json_val);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(&map) {
        let _ = std::fs::write(&path, text);
    }
}

fn hydrate_persisted_ugs(lua: &Lua) -> mlua::Result<()> {
    let Some(path) = ugs_settings_path() else { return Ok(()) };
    let Ok(text) = std::fs::read_to_string(&path) else { return Ok(()) };
    let Ok(map) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text) else {
        return Ok(());
    };
    let Ok(t) = ugs(lua) else { return Ok(()) };
    for (k, val) in map {
        if !PERSISTED_UGS_KEYS.contains(&k.as_str()) {
            continue;
        }
        let lv = match val {
            serde_json::Value::Bool(b) => Value::Boolean(b),
            serde_json::Value::Number(n) => match n.as_f64() {
                Some(f) => Value::Number(f),
                None => continue,
            },
            serde_json::Value::String(s) => Value::String(lua.create_string(s)?),
            serde_json::Value::Object(o) => {
                let Some(en) = o.get("enum").and_then(|v| v.as_str()) else { continue };
                let Some(ev) = o.get("value").and_then(|v| v.as_u64()) else { continue };
                enum_val(lua, en, ev as u32)?
            }
            _ => continue,
        };
        if !matches!(lv, Value::Nil) {
            let _ = t.raw_set(k.as_str(), lv.clone());
            match k.as_str() {
                "MasterVolume" => {
                    if let Value::Number(n) = lv {
                        crate::audio::set_master_global(n as f32);
                    }
                }
                "UiNavigationKeyBindEnabled" => {
                    crate::gui::share().ui_nav_toggle_disabled = !matches!(lv, Value::Boolean(true));
                }
                "SavedQualityLevel" => {
                    let level = match &lv {
                        Value::UserData(u) => u.borrow::<crate::ltypes::LEnumItem>().ok().map(|e| e.value as u8),
                        Value::Integer(i) => Some((*i).clamp(0, 10) as u8),
                        Value::Number(f) => Some((*f as i64).clamp(0, 10) as u8),
                        _ => None,
                    };
                    if let Some(level) = level {
                        crate::gui::share().saved_quality = Some(level.min(10));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Fires `name` on `r` now, each handler in its own thread, as Roblox does
/// for events that fire synchronously (Logger.MessageOut).
fn fire_sync(lua: &Lua, r: Ref, name: &str, args: Vec<Value>) {
    let key = (r, name.to_string());
    let (funcs, waiters) = {
        let Ok(mut s) = signals(lua) else { return };
        let funcs: Vec<(Function, u8)> = s.conns.get(&key).map(|v| v.iter().map(|c| (c.func.clone(), c.ident)).collect()).unwrap_or_default();
        s.remove_connections(&key, false, |c| c.once);
        let waiters: Vec<mlua::Thread> = s.waiters.remove(&key).unwrap_or_default().into_iter().map(|(_, t)| t).collect();
        (funcs, waiters)
    };
    for (f, ident) in funcs {
        match lua.create_thread(f) {
            Ok(th) => {
                crate::runtime::security::set(&th, ident);
                resume(lua, &th, args.clone())
            }
            Err(e) => report(lua, &e),
        }
    }
    for th in waiters {
        resume(lua, &th, args.clone());
    }
}

pub fn step(lua: &Lua, dt: f64) -> mlua::Result<()> {
    // WebViewService: page JavaScript calls queued by the host bridge.
    if let Some(h) = webview_host() {
        let calls = h.take_js_calls();
        if !calls.is_empty() {
            let svc = {
                let w = world(lua)?;
                let d = w.d();
                d.find_child(d.dom.root_ref(), "WebViewService")
            };
            if let Some(r) = svc {
                for msg in calls {
                    fire_sync(lua, r, "OnJavaScriptCall", vec![s(lua, &msg)?]);
                }
            }
        }
    }
    // (RunService.FrameTime: simulated under --fixed-dt)
    let edit = world(lua).is_ok_and(|w| w.mode == RunMode::Edit);
    let now = rustudio_core::sim_clock::now();
    let hooked = {
        let mut st = state(lua)?;
        if let Some(prev) = st.last_step.replace(now) {
            st.frame_time = now.duration_since(prev).as_secs_f64();
        }
        st.step_started = Some(now);
        if !edit {
            // The physics step's own time (play.rs's p3 section), per step.
            let (ms, calls) = rustudio_core::bench::section_total("p3_physics_step");
            let (pms, pcalls) = std::mem::replace(&mut st.physics_prev, (ms, calls));
            if calls > pcalls && ms >= pms {
                st.physics_step = (ms - pms) / (calls - pcalls) as f64 / 1000.0;
            }
        }
        st.sim_hooked
    };
    // BindToSimulation / BindToAnimation run inside the physics step: just
    // before this frame's PostSimulation.
    if hooked {
        let mut w = world(lua)?;
        let rs = w.doc.as_ref().and_then(|d| d.find_child(d.dom.root_ref(), "RunService"));
        if let Some(rs) = rs {
            // The fire sits in `now` (Immediate places) or `events` (Deferred).
            if let Some(i) = w.now.iter().position(|e| e.0 == rs && e.1 == "PostSimulation") {
                let seq = w.now[i].3;
                let args = w.now[i].2.clone();
                w.now.insert(i, (rs, "__svc_sim".to_string(), args, seq));
            } else if let Some(i) = w.events.iter().position(|e| e.0 == rs && e.1 == "PostSimulation") {
                let (seq, depth) = (w.events[i].3, w.events[i].4);
                let args = w.events[i].2.clone();
                w.events.insert(i, (rs, "__svc_sim".to_string(), args, seq, depth));
            }
        }
    }
    tag_and_service_events(lua)?;
    flush_item_changed(lua)?;
    pump_streams(lua)?;
    Ok(())
}

/// CollectionService.TagAdded / TagRemoved and ServiceProvider.ServiceAdded
/// / ServiceRemoving, worked out once a frame from what changed.
fn tag_and_service_events(lua: &Lua) -> mlua::Result<()> {
    let (added, removed, svc_new, svc_gone, root) = {
        let w = world(lua)?;
        let Some(d) = w.doc.as_ref() else { return Ok(()) };
        let root = d.dom.root_ref();
        let mut added = Vec::new();
        let mut removed = Vec::new();
        TAG_FIRES.with(|q| {
            let mut q = q.borrow_mut();
            let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut *q).into_iter().partition(|e| e.0 == root);
            *q = rest;
            for (_, add, t) in mine {
                if add { added.push(t) } else { removed.push(t) }
            }
        });
        let (mut svc_new, mut svc_gone) = (Vec::new(), Vec::new());
        let mut st = state(lua)?;
        let version = (root, d.tree_revision);
        if (w.hears(root, "ServiceAdded") || w.hears(root, "ServiceRemoving"))
            && st.services.as_ref().is_none_or(|(prev, _)| *prev != version)
        {
            let api = rustudio_core::api::get();
            let now: HashSet<Ref> = d
                .dom
                .get_by_ref(root)
                .map(|i| i.children().to_vec())
                .unwrap_or_default()
                .into_iter()
                .filter(|c| {
                    d.dom.get_by_ref(*c).is_some_and(|i| api.and_then(|a| a.classes.get(i.class.as_str())).is_some_and(|c| c.service))
                })
                .collect();
            if let Some((_, prev)) = &st.services {
                svc_new = now.difference(prev).copied().collect();
                svc_gone = prev.difference(&now).copied().collect();
            }
            st.services = Some((version, now));
        }
        (added, removed, svc_new, svc_gone, root)
    };
    if !added.is_empty() || !removed.is_empty() {
        let f = impl_fn(lua, "tag_check")?;
        f.call::<()>((lua.create_sequence_from(added)?, lua.create_sequence_from(removed)?))?;
    }
    for s in svc_new {
        let v = inst_value(lua, s)?;
        world(lua)?.fire(root, "ServiceAdded", vec![v]);
    }
    for s in svc_gone {
        let v = inst_value(lua, s)?;
        world(lua)?.fire(root, "ServiceRemoving", vec![v]);
    }
    Ok(())
}

// ------------------------------------------------------------------ ItemChanged

thread_local! {
    /// Property changes waiting to become DataModel.ItemChanged: (instance,
    /// property). Queued by `World::fire` for each Changed while the
    /// DataModel has listeners.
    static ITEM_CHANGED: std::cell::RefCell<Vec<(Ref, Ref, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    /// CollectionService tag fires ("TagAdded:x" / "TagRemoved:x") this
    /// frame: (DataModel root, added?, tag).
    static TAG_FIRES: std::cell::RefCell<Vec<(Ref, bool, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Called by `World::fire` for every Changed and Tag… fire (even on
/// instances nobody listens to).
pub fn on_fire(w: &World, r: Ref, name: &str, args: &[Value]) {
    let Some(d) = w.doc.as_ref() else { return };
    let root = d.dom.root_ref();
    if name != "Changed" {
        let (added, tag) = match (name.strip_prefix("TagAdded:"), name.strip_prefix("TagRemoved:")) {
            (Some(t), _) => (true, t),
            (_, Some(t)) => (false, t),
            _ => return,
        };
        if !w.listening.contains(&r) {
            return;
        }
        TAG_FIRES.with(|q| {
            let mut q = q.borrow_mut();
            if q.len() > 50_000 {
                q.clear();
            }
            q.push((root, added, tag.to_string()));
        });
        return;
    }
    if !w.item_changed {
        return;
    }
    // A ValueBase's Changed carries the new value: its property is Value.
    let prop = match args.first() {
        Some(Value::String(s)) => s.to_string_lossy(),
        _ => "Value".to_string(),
    };
    ITEM_CHANGED.with(|q| {
        let mut q = q.borrow_mut();
        // A DataModel that stopped stepping (its session ended) never takes its own.
        if q.len() > 50_000 {
            q.clear();
        }
        q.push((root, r, prop));
    });
}

fn flush_item_changed(lua: &Lua) -> mlua::Result<()> {
    let (root, listening) = {
        let w = world(lua)?;
        (w.d().dom.root_ref(), w.item_changed)
    };
    if !listening && ITEM_CHANGED.with(|q| q.borrow().is_empty()) {
        return Ok(());
    }
    // Server and client share this thread: take only this DataModel's.
    let list: Vec<(Ref, String)> = ITEM_CHANGED.with(|q| {
        let mut q = q.borrow_mut();
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut *q).into_iter().partition(|e| e.0 == root);
        *q = rest;
        mine.into_iter().map(|(_, r, p)| (r, p)).collect()
    });
    for (r, prop) in list {
        // Only instances still in the DataModel.
        let inside = {
            let w = world(lua)?;
            let d = w.d();
            let mut cur = Some(r);
            let mut found = false;
            while let Some(c) = cur {
                if c == root {
                    found = true;
                    break;
                }
                cur = d.dom.get_by_ref(c).map(|i| i.parent()).filter(|p| !p.is_none());
            }
            found && r != root
        };
        if !inside {
            continue;
        }
        let v = inst_value(lua, r)?;
        let p = Value::String(lua.create_string(&prop)?);
        world(lua)?.fire(root, "ItemChanged", vec![v, p]);
    }
    // Still connected to (or waited on)? Off again once nothing is: a
    // connect turns it back on at once (runtime.rs rs_connect).
    let on = crate::runtime::hears(lua, root, "ItemChanged");
    world(lua)?.item_changed = on;
    Ok(())
}

// ------------------------------------------------------------------ SerializationService

/// `__svc_serialize({instances})` → buffer: an rbxm (binary model), as
/// Studio's SerializeInstancesAsync writes ("<roblox!" header).
fn serialize(lua: &Lua, list: Table) -> mlua::Result<Value> {
    let mut refs = Vec::new();
    for v in list.sequence_values::<Value>() {
        match opt_inst(&v?) {
            Some(r) => refs.push(r),
            None => return Err(rt_err("Unable to cast value to Objects")),
        }
    }
    if refs.is_empty() {
        return Err(rt_err("No instances provided for serialization"));
    }
    {
        // Studio serializeInstancesAsync pre-validates the instances' class
        // descriptors (canSaveOrPublishClassDescriptors) and answers the
        // error callback synchronously. Rove has no per-class save flag, so
        // a class neither the reflection database nor the API dump knows
        // stands in for a descriptor that cannot save or publish.
        let w = world(lua)?;
        let d = w.d();
        for r in &refs {
            let known = d
                .dom
                .get_by_ref(*r)
                .is_some_and(|i| rustudio_core::doc::class_known(&i.class));
            if !known {
                return Err(rt_err("Provided instances can't be serialized"));
            }
        }
    }
    let mut out = Vec::new();
    {
        let w = world(lua)?;
        rbx_binary::to_writer(&mut out, &w.d().dom, &refs).map_err(|e| rt_err(e.to_string()))?;
    }
    Ok(Value::Buffer(lua.create_buffer(out)?))
}

/// `__svc_deserialize(buffer)` → {instances}, parentless copies.
fn deserialize(lua: &Lua, v: Value) -> mlua::Result<Table> {
    let Value::Buffer(b) = v else { return Err(rt_err("Argument 1 missing or nil")) };
    let bytes = b.to_vec();
    if !bytes.starts_with(b"<roblox!") {
        return Err(rt_err("Serializer::checkHeaderForXML can't read header"));
    }
    let dom = rbx_binary::from_reader(std::io::Cursor::new(bytes)).map_err(|e| rt_err(e.to_string()))?;
    let roots = dom.root().children().to_vec();
    let made: Vec<Ref> = {
        let mut w = world(lua)?;
        let dest = &mut w.dm().dom;
        roots.iter().map(|r| dom.clone_into_external(*r, dest)).collect()
    };
    let t = lua.create_table()?;
    for (i, r) in made.into_iter().enumerate() {
        t.set(i + 1, inst_value(lua, r)?)?;
    }
    Ok(t)
}

/// The ChangeHistoryService instance, made on demand like GetService does:
/// queued history events need a Ref to fire on, and an offline DataModel
/// may not carry one.
fn chs_instance(w: &mut World) -> Ref {
    let root = w.d().dom.root_ref();
    if let Some(r) = w.d().find_child(root, "ChangeHistoryService") {
        return r;
    }
    let r = w
        .dm()
        .dom
        .insert(root, rbx_dom_weak::InstanceBuilder::new("ChangeHistoryService").with_name("ChangeHistoryService"));
    w.dm().mark_tree(r);
    w.structure_changed = true;
    r
}

/// Fires the CHS events doc_history queued (OnUndo / OnRedo / the recording
/// pair), in order. Studio's plugin host pumps them after the calling code
/// yields; the Lua CHS calls pump them here instead.
fn chs_pump(lua: &Lua) -> mlua::Result<()> {
    use rustudio_core::doc::HistoryEvent;
    let mut w = world(lua)?;
    let events = w.dm().take_history_events();
    if events.is_empty() {
        return Ok(());
    }
    let r = chs_instance(&mut w);
    for ev in events {
        match ev {
            HistoryEvent::Undo(label) => w.fire(r, "OnUndo", vec![s(lua, &label)?]),
            HistoryEvent::Redo(label) => w.fire(r, "OnRedo", vec![s(lua, &label)?]),
            HistoryEvent::RecordingStarted { name, display } => {
                let d = match display {
                    Some(d) => s(lua, &d)?,
                    None => Value::Nil,
                };
                w.fire(r, "OnRecordingStarted", vec![s(lua, &name)?, d]);
            }
            HistoryEvent::RecordingFinished { name, display, id, op } => {
                let opv = enum_val(lua, "FinishRecordingOperation", op as u32)?;
                w.fire(r, "OnRecordingFinished", vec![s(lua, &name)?, s(lua, &display)?, s(lua, &id)?, opv, Value::Nil]);
            }
        }
    }
    Ok(())
}

const SER_LUA: &str = r#"
local ser, deser = ...
local M = __rs_lua_methods
local function clean(e) return (string.gsub(string.gsub(tostring(e), "^runtime error: ", ""), "\n.*$", "")) end
local function call(f, ...)
	local ok, r = pcall(f, ...)
	if not ok then error(clean(r), 0) end
	return r
end
local function wait()
	local co, ismain = coroutine.running()
	if co and not ismain then task.wait() end
end
M.SerializeInstancesAsync = function(self, list)
	if type(list) ~= "table" then error("Argument 1 missing or nil", 0) end
	local b = call(ser, list)
	wait()
	return b
end
M.DeserializeInstancesAsync = function(self, b)
	if typeof(b) ~= "buffer" then error("Argument 1 missing or nil", 0) end
	local r = call(deser, b)
	wait()
	return r
end
"#;

#[cfg(test)]
mod offline_data_model_tests {
    use crate::runtime::{RunMode, Runtime, World};
    use rustudio_core::doc::Document;

    #[test]
    fn api_tail_offline_server_region_is_read_only() {
        let runtime = Runtime::new().unwrap();
        runtime.enter(World::new(Document::new_place(), RunMode::Run));
        runtime.bind_globals().unwrap();
        runtime.lua.load(r#"
            assert(game.ServerRegion == "")
            local ok, err = pcall(function() game.ServerRegion = "invalid" end)
            assert(not ok and err == "Unable to assign property ServerRegion. Property is read only")
        "#).exec().unwrap();
        runtime.leave();
    }

    #[test]
    fn coreui_settings_and_guistate_side_effects() {
        use crate::runtime::security;
        let runtime = Runtime::new().unwrap();
        let mut w = World::new(Document::new_place(), RunMode::Play);
        w.side = crate::runtime::Side::Client;
        runtime.enter(w);
        runtime.bind_globals().unwrap();
        {
            let mut sh = crate::gui::share();
            sh.core_menu_open = false;
            sh.fullscreen_req = None;
            sh.microprofiler_req = None;
            sh.saved_quality = None;
            sh.ui_nav_toggle_disabled = false;
        }
        security::with_main_identity(&runtime.lua, security::CORE, || {
            runtime.lua.load(r#"
                local GS = game:GetService("GuiService")
                local ugs = UserSettings():GetService("UserGameSettings")
                GS:SetMenuIsOpen(true, "SettingsMenu")
                assert(GS.MenuIsOpen == true)
                ugs.Fullscreen = true
                ugs.OnScreenProfilerEnabled = true
                ugs.SavedQualityLevel = Enum.SavedQualitySetting.QualityLevel4
                ugs.UiNavigationKeyBindEnabled = false
                ugs.ReducedMotion = true
                assert(GS.ReducedMotionEnabled == true)

                local btn = Instance.new("TextButton")
                local states = {}
                btn:GetPropertyChangedSignal("GuiState"):Connect(function()
                    table.insert(states, btn.GuiState.Name)
                end)
                btn.Interactable = false
                btn.Interactable = true
                assert(#states == 2 and states[1] == "NonInteractable" and states[2] == "Idle",
                    "expected NonInteractable->Idle, got " .. table.concat(states, ","))
            "#).exec()
        }).unwrap();
        runtime.dispatch();
        {
            let sh = crate::gui::share();
            assert!(sh.core_menu_open);
            assert_eq!(sh.fullscreen_req, Some(true));
            assert_eq!(sh.microprofiler_req, Some(true));
            assert_eq!(sh.saved_quality, Some(4));
            assert!(sh.ui_nav_toggle_disabled);
        }
        security::with_main_identity(&runtime.lua, security::CORE, || {
            runtime.lua.load(r#"
                game:GetService("GuiService"):SetMenuIsOpen(false, "SettingsMenu")
            "#).exec()
        }).unwrap();
        assert!(!crate::gui::share().core_menu_open);
        runtime.leave();
    }
}
