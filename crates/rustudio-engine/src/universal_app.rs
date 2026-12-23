//! The Player UniversalApp (Roblox's LuaApp home) as a live world.
//!
//! The model is fetched from the pinned Player deployment
//! (`studio_content::install_universal_app`, SHA-256 checked), every
//! script is signature-checked and opcode-normalized off the render
//! thread ([`start`]/[`status`], like the InExperience preparation in
//! player_experience.rs), and [`AppWorld`] then boots
//! `LuaAppStarterScript` in its own Runtime/Document: the entry waits
//! for `Players.LocalPlayer`, mounts `CoreGui.App` with Roact, and from
//! there the home is Roblox's own server-driven UI (its HTTP goes
//! through the signed-in session, services_http's internal path).
//!
//! The editor owns one AppWorld while the player's home is up: it
//! steps it per frame, draws its CoreGui with a dedicated engine Gui,
//! forwards the Gui events, and polls the two host requests the app
//! cannot do itself — ExperienceService.LaunchExperience (join a
//! place) and AccountService.MagicLogin (open sign-in).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rbx_dom_weak::types::{Ref, Variant};
use rbx_dom_weak::{ustr, InstanceBuilder};

use rustudio_core::assets::AssetStore;
use rustudio_core::core_scripts::{Bytecode, Patch};
use rustudio_core::doc::Document;
use rustudio_core::mech;
use rustudio_core::log::Level;
use rustudio_render::camera::Camera;

use crate::gui::{DrawIn, Gui, Roots};
use crate::runtime::{Runtime, RunMode, Side, World};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    NotStarted,
    Preparing,
    Ready,
    Failed(String),
}

enum State {
    NotStarted,
    Preparing,
    Ready(Arc<Patch>),
    Failed(String),
}

static STATE: Mutex<State> = Mutex::new(State::NotStarted);

/// Starts (or retries, after [`retry`]) preparation of the pinned
/// UniversalApp model on a worker thread. Calling while preparing or
/// ready is harmless.
pub fn start() {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(*state, State::Preparing | State::Ready(_)) {
        return;
    }
    *state = State::Preparing;
    let spawn = std::thread::Builder::new().name("universal-app".into()).spawn(|| {
        let result = std::panic::catch_unwind(|| {
            let path = rustudio_core::studio_content::install_universal_app()?;
            prepare_verified(&path)
        })
        .unwrap_or_else(|_| Err("UniversalApp preparation panicked".into()));
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        *state = match result {
            Ok(patch) => {
                log::info!("UniversalApp verified and prepared");
                State::Ready(Arc::new(patch))
            }
            Err(e) => {
                log::warn!("UniversalApp unavailable: {e}");
                State::Failed(e)
            }
        };
    });
    if let Err(e) = spawn {
        *state = State::Failed(format!("could not start UniversalApp worker: {e}"));
    }
}

/// Resets a failed preparation so the next [`start`] retries (the
/// editor calls this when connectivity returns).
pub fn retry() {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(*state, State::Failed(_)) {
        *state = State::NotStarted;
    }
}

pub fn status() -> Status {
    match &*STATE.lock().unwrap_or_else(|e| e.into_inner()) {
        State::NotStarted => Status::NotStarted,
        State::Preparing => Status::Preparing,
        State::Ready(_) => Status::Ready,
        State::Failed(e) => Status::Failed(e.clone()),
    }
}

fn prepared_patch() -> Result<Arc<Patch>, String> {
    match &*STATE.lock().unwrap_or_else(|e| e.into_inner()) {
        State::Ready(patch) => Ok(patch.clone()),
        State::Failed(e) => Err(e.clone()),
        State::Preparing => Err("UniversalApp is still preparing".into()),
        State::NotStarted => Err("UniversalApp preparation was not started".into()),
    }
}

/// Prepare only the model matching the built-in hash: decode it, check
/// it carries the LuaApp entry, then signature-check and normalize
/// every script's bytecode (the probe's treatment, generalized: the
/// entry and the LuauForge chunks alike).
fn prepare_verified(path: &Path) -> Result<Patch, String> {
    let bytes = rustudio_core::studio_content::read_verified_universal_app(path)?;
    let mut patch = rustudio_core::core_scripts::decode(&bytes)?;
    fn named_child(patch: &Patch, parent: Ref, name: &str) -> Option<Ref> {
        patch
            .dom
            .get_by_ref(parent)?
            .children()
            .iter()
            .copied()
            .find(|r| patch.dom.get_by_ref(*r).is_some_and(|i| i.name == name))
    }
    let root = named_child(&patch, patch.dom.root_ref(), "PatchRoot")
        .ok_or("UniversalApp has no PatchRoot")?;
    let scripts = named_child(&patch, root, "CoreScripts")
        .ok_or("UniversalApp has no CoreScripts")?;
    let has_entry = patch
        .dom
        .get_by_ref(scripts)
        .map(|s| {
            s.children()
                .iter()
                .any(|r| {
                    patch.dom.get_by_ref(*r).is_some_and(|i| i.name == "LuaAppStarterScript")
                        && patch.bytecode.contains_key(r)
                })
        })
        .unwrap_or(false);
    if !has_entry {
        return Err("UniversalApp has no LuaAppStarterScript bytecode".into());
    }
    let trust =
        rustudio_join::program_check::PublicTrust::embedded().map_err(|e| e.to_string())?;
    let mut prepared: HashMap<Bytecode, Bytecode> = HashMap::new();
    for source in patch.bytecode.values_mut() {
        if let Some(existing) = prepared.get(source) {
            *source = existing.clone();
            continue;
        }
        let body = source
            .strip_prefix(&[0x52, 0x7a, 0x10, 0x4a, 0x5b, 0x32, 0x09, 0xe0])
            .ok_or("UniversalApp script has an unexpected wrapper")?;
        trust
            .verify_player_app_probe(body)
            .map_err(|e| format!("UniversalApp signature: {e}"))?;
        let normalized = rustudio_join::bytecode_format::normalize_player_app_probe(body)
            .map_err(|e| format!("UniversalApp bytecode: {e}"))?;
        let m = &normalized.metadata;
        if m["bytecode_version"] != 14
            || m["type_version"] != 3
            || m["trailer_bytes"] != 24
            || m["prototype_extension_bytes"] != 0
        {
            return Err("UniversalApp has unsupported bytecode metadata".into());
        }
        let normalized: Bytecode = Arc::from(normalized.bytes);
        prepared.insert(source.clone(), normalized.clone());
        *source = normalized;
    }
    log::info!(
        "UniversalApp: prepared {} scripts ({} distinct)",
        patch.bytecode.len(),
        prepared.len()
    );
    Ok(patch)
}

/// The signed-in identity the app world boots for (`user_id` 0 and a
/// plain name when signed out: LuaApp then shows its sign-in flow).
pub struct Identity {
    pub user_id: u64,
    pub name: String,
    pub display_name: String,
}

/// One running UniversalApp: its own Runtime entered with its own
/// Document, stepped and drawn by the editor while the home is up.
pub struct AppWorld {
    rt: Runtime,
    gui: Gui,
    cam: Camera,
    /// Whether the last [`AppWorld::render_vfs`] rendered any
    /// ViewportFrame (Catalog/avatar 3D previews): the only 3D the
    /// home draws. Frames without one do no 3D GPU work at all.
    vf_active: bool,
    /// LuaAppDiag v4 (below): the line-ring dump already fired once.
    diag_dumped: std::cell::Cell<bool>,
    /// UA-TREE diagnostic: accumulated script time and how many
    /// CoreGui tree dumps have run (at ~5s and ~20s after boot).
    age: std::cell::Cell<f64>,
    tree_dumps: std::cell::Cell<u32>,
}

impl AppWorld {
    /// Installs the prepared model in a fresh document, seeds the
    /// fixture LocalPlayer the entry script waits for, and starts
    /// `LuaAppStarterScript` at CoreScript identity.
    pub fn new(identity: &Identity) -> Result<Self, String> {
        let patch = prepared_patch()?;
        let mut doc = Document::new_place();
        // The services LuaApp resolves that a place is not born with:
        // pre-create them so the doc matches the client's app DataModel
        // (GetService would create them lazily anyway).
        {
            let root = doc.dom.root_ref();
            for svc in mech::UNIVERSAL_APP_SERVICES {
                if doc.find_child(root, svc).is_none() {
                    doc.dom.insert(root, InstanceBuilder::new(*svc).with_name(*svc));
                }
            }
        }
        let installed = rustudio_core::core_scripts::install_cloned(&mut doc, &patch)?;
        if !installed.scripts.contains_key("LuaAppStarterScript") || installed.modules.is_empty() {
            return Err("UniversalApp patch is missing its entry or modules".into());
        }
        // LUAUWEAVE_MAIN waits for Players.LocalPlayer before mounting,
        // so the fixture player goes in before the entry starts.
        let players = doc
            .find_child(doc.dom.root_ref(), "Players")
            .ok_or("UniversalApp document has no Players")?;
        let name = if identity.name.is_empty() { "Player".to_string() } else { identity.name.clone() };
        let player = doc
            .dom
            .insert(players, InstanceBuilder::new("Player").with_name(name.clone()));
        if let Some(p) = doc.dom.get_by_ref_mut(player) {
            p.properties
                .insert(ustr("UserId"), Variant::Int64(identity.user_id as i64));
            let disp = if identity.display_name.is_empty() {
                name.clone()
            } else {
                identity.display_name.clone()
            };
            p.properties.insert(ustr("DisplayName"), Variant::String(disp));
        }
        doc.dom
            .get_by_ref_mut(players)
            .unwrap()
            .properties
            .insert(ustr("LocalPlayer"), Variant::Ref(player));

        let rt = Runtime::new().map_err(|e| e.to_string())?;
        let mut world = World::new(doc, RunMode::Client);
        world.side = Side::Client;
        world.core_scripts = installed;
        rt.enter(world);
        rt.bind_globals().map_err(|e| e.to_string())?;
        // The entry's error reporter does arithmetic on these flags at
        // module load; a real client receives them from its flag
        // service. Placeholder positives as in the boot probe.
        crate::runtime::security::with_main_identity(&rt.lua, crate::runtime::security::CORE, || {
            rt.lua
                .load(
                    r#"
                    game:DefineFastInt("LuaAppErrorReporterRateLimitThreshold", 3)
                    game:DefineFastInt("LuaAppErrorReporterRateLimitIntervalInSec", 600)
                    game:DefineFastFlag("DebugUnmuteLuaErrors", true)
                    -- LuaApp's production ClientAppSettings have these on;
                    -- at the bundle's compiled-in false defaults they
                    -- compose into a nil call: aPj.luau (the Sdui pages
                    -- behind every tile click) calls
                    -- useCollectionLayoutConfig unless CompositionAlways
                    -- is on, but aBQ.luau only loads that module when
                    -- LayoutParamsInContext is on — both off is a nil
                    -- call in render, which React catches by unmounting
                    -- the root (black screen). DefineFastFlag is
                    -- define-if-absent, so these win.
                    game:DefineFastFlag("LuaAppLayoutParamsInContext2", true)
                    game:DefineFastFlag("LuaAppCompositionAlways4", true)
                    -- [UA-DIAG] (remove once Home loads) UniversalApp's
                    -- Rodux error reporter mutes reducer/flush errors
                    -- behind that flag (bb.luau defines it false;
                    -- DefineFastFlag is define-if-absent here, so the
                    -- true above wins and G.luau's mutedError throws
                    -- instead of vanishing into telemetry). Capture the
                    -- store by patching Rodux.Store.new (require shares
                    -- the module cache; the _G devtools hook never fired
                    -- from this sandboxed env) and log the Startup slice
                    -- as it dispatches: Home's loader never leaves
                    -- Fetching, and this says whether Done was
                    -- dispatched, swallowed by a reducer, or lost in a
                    -- flush aborted by an earlier subscriber.
                    pcall(function()
                        local Rodux = require(game:GetService("CorePackages").Packages.Rodux)
                        local origNew = Rodux.Store.new
                        Rodux.Store.new = function(reducer, state, middlewares, errorReporter, devtools)
                            local store = origNew(reducer, state, middlewares, errorReporter, devtools)
                            Rodux._uaStore = store
                            _G.__UA_STORE__ = store
                            warn("[UA-RODUX] captured store")
                            store.changed:connect(function(ns, os)
                                pcall(function()
                                    if ns.Startup ~= os.Startup then
                                        warn(string.format("[UA-STARTUP] Home=%s All=%s",
                                            tostring(ns.Startup and ns.Startup.HomePageDataStatus),
                                            tostring(ns.Startup and ns.Startup.FetchHomePageDataStatusAll)))
                                    end
                                    if ns.OmniRecommendations ~= os.OmniRecommendations then
                                        local h = ns.OmniRecommendations and ns.OmniRecommendations.Home
                                        warn("[UA-OMNI] hasHome=" .. tostring(h ~= nil) .. " sorts=" .. tostring(h and h.sorts and #h.sorts))
                                    end
                                    local noi = ns.Personalization and ns.Personalization.OrderedOmniItems and ns.Personalization.OrderedOmniItems.Home
                                    local ooi = os.Personalization and os.Personalization.OrderedOmniItems and os.Personalization.OrderedOmniItems.Home
                                    if noi ~= ooi then
                                        warn("[UA-ITEMS] hasLocal=" .. tostring(noi and noi.hasLocalItems) .. " all=" .. tostring(noi and noi.allItems and #noi.allItems))
                                    end
                                end)
                            end)
                            return store
                        end
                        warn("[UA-RODUX] Store.new patched")
                    end)
                    task.defer(function()
                        pcall(function()
                            local cp = game:GetService("CorePackages")
                            local pkgs = cp and cp:FindFirstChild("Packages")
                            local pm = pkgs and pkgs:FindFirstChild("Promise")
                            if not pm then return end
                            local ok, Promise = pcall(require, pm)
                            if ok and Promise and Promise.onUnhandledRejection then
                                Promise.onUnhandledRejection(function(...)
                                    local parts = {}
                                    for i = 1, select('#', ...) do parts[i] = tostring((select(i, ...))) end
                                    warn("[UA-PROMISE-UNHANDLED] " .. table.concat(parts, " | "))
                                end)
                                warn("[UA-PROMISE] unhandled-rejection hook installed")
                            end
                        end)
                    end)
                    -- [REACT-DIAG] a render error React catches unmounts
                    -- the whole tree (black screen on tile click): log the
                    -- captured error and its component stack line by line.
                    -- Patch the shared module tables pre-starter (require
                    -- cache, as with Rodux above); if the usual _Index paths
                    -- move between bundle versions, find them by name.
                    pcall(function()
                        local cp = game:GetService("CorePackages")
                        local pkgs = cp and cp:FindFirstChild("Packages")
                        local idx = pkgs and pkgs:FindFirstChild("_Index")
                        local function find_mod(name)
                            if not idx then return nil end
                            for _, d in ipairs(idx:GetDescendants()) do
                                if d.Name == name and d:IsA("ModuleScript") then
                                    local ok, m = pcall(require, d)
                                    if ok then return m end
                                end
                            end
                            return nil
                        end
                        local function split_warn(tag, s)
                            for line in string.gmatch(tostring(s), "[^\n]+") do
                                warn(tag .. " " .. line)
                            end
                        end
                        local eh = find_mod("ErrorHandling.roblox")
                        if eh and eh.describeError then
                            local orig = eh.describeError
                            eh.describeError = function(val)
                                warn("[REACT-ERR] " .. tostring(val))
                                local ok, tb = pcall(debug.traceback, nil, 2)
                                if ok and tb then split_warn("[REACT-STACK]", tb) end
                                return orig(val)
                            end
                            warn("[REACT-DIAG] ErrorHandling hook installed")
                        else
                            warn("[REACT-DIAG] ErrorHandling.roblox not found")
                        end
                        local el = find_mod("ReactFiberErrorLogger")
                        if el and el.logCapturedError then
                            local orig = el.logCapturedError
                            el.logCapturedError = function(fiber, info)
                                warn("[REACT-COMP] fiber=" .. tostring(fiber and fiber.type) .. " value=" .. tostring(info and info.value) .. " stack=" .. tostring(info and info.stack))
                                if info and info.stack then
                                    split_warn("[REACT-CSTACK]", info.stack)
                                end
                                return orig(fiber, info)
                            end
                            warn("[REACT-DIAG] ReactFiberErrorLogger hook installed")
                        else
                            warn("[REACT-DIAG] ReactFiberErrorLogger not found")
                        end
                    end)
                    warn("[UA-DIAG] hooks installed")
                    "#,
                )
                .exec()
        })
        .map_err(|e| crate::runtime::describe_error(&e))?;
        // Diagnostic (AppWorld only): React catches render errors with
        // its own xpcall and rethrows the bare message, so thread
        // tracebacks only ever name the scheduler frame. Wrap
        // pcall/xpcall in this Lua state (host globals and the scripts'
        // shared globals alike) to warn each distinct caught error with
        // its stack; error values and handler results pass through
        // unchanged.
        {
            let wrappers: mlua::Table = rt
                .lua
                .load(
                    r#"
                    local _pcall, _xpcall = pcall, xpcall
                    local seen = {}
                    local function diag(err)
                        if type(err) == "string" and not seen[err] then
                            seen[err] = true
                            _pcall(function() warn("[LuaAppDiag] " .. err) end)
                            _pcall(function() warn("[LuaAppDiag] " .. debug.traceback(err, 1)) end)
                        end
                        return err
                    end
                    return {
                        pcall = function(f, ...)
                            return _xpcall(f, diag, ...)
                        end,
                        xpcall = function(f, msgh, ...)
                            return _xpcall(f, function(e)
                                diag(e)
                                if msgh then
                                    return msgh(e)
                                end
                                return e
                            end, ...)
                        end,
                    }
                    "#,
                )
                .call::<mlua::Table>(())
                .map_err(|e| crate::runtime::describe_error(&e))?;
            let wp: mlua::Function = wrappers.get("pcall").map_err(|e| e.to_string())?;
            let wx: mlua::Function = wrappers.get("xpcall").map_err(|e| e.to_string())?;
            // Stash for new_env (globals_parity): every script env created
            // from now on gets the wrappers as raw entries. UniversalApp's
            // chunks run in fresh privileged envs whose global lookups
            // read through rs_env_mt to the public table — patching _G and
            // rustudio_shared alone (v2) never fired for them.
            let _ = rt.lua.set_named_registry_value("rs_luapp_diag", wrappers.clone());
            // raw_set bypasses any locking metatable on the tables.
            let g_p = rt.lua.globals().raw_set("pcall", wp.clone()).is_ok();
            let g_x = rt.lua.globals().raw_set("xpcall", wx.clone()).is_ok();
            let (s_p, s_x) = match rt.lua.named_registry_value::<mlua::Table>("rustudio_shared") {
                Ok(public) => (
                    public.raw_set("pcall", wp.clone()).is_ok(),
                    public.raw_set("xpcall", wx.clone()).is_ok(),
                ),
                Err(_) => (false, false),
            };
            // The scripts' own _G tables and the env metatable's __index
            // target, wherever they already exist.
            let (mut t_p, mut t_x) = (Vec::new(), Vec::new());
            for key in ["rs_script_G", "rs_privileged_G"] {
                if let Ok(Some(t)) = rt.lua.named_registry_value::<Option<mlua::Table>>(key) {
                    t_p.push(key);
                    let _ = t.raw_set("pcall", wp.clone());
                    let _ = t.raw_set("xpcall", wx.clone());
                    t_x.push(key);
                }
            }
            let mut mt_p = false;
            if let Ok(mt) = rt.lua.named_registry_value::<mlua::Table>("rs_env_mt") {
                if let Ok(idx) = mt.raw_get::<mlua::Table>("__index") {
                    mt_p = idx.raw_set("pcall", wp.clone()).is_ok()
                        && idx.raw_set("xpcall", wx.clone()).is_ok();
                }
            }
            log::info!(
                "LuaAppDiag wrappers: globals pcall={g_p} xpcall={g_x} shared pcall={s_p} xpcall={s_x} envG={t_p:?}/{t_x:?} envmt_index={mt_p}"
            );
            // Self-tests: through _G (as v2) and through a fresh privileged
            // env (as UniversalApp's chunks run). The env one firing is what
            // distinguishes an __index/env-lookup miss from Luau fastcall
            // resolution bypassing the env altogether.
            let _ = rt
                .lua
                .load("pcall(function() error('[LuaAppDiag] self-test') end)")
                .exec();
            if let Ok(env) = crate::globals_parity::new_privileged_env(&rt.lua, None) {
                let _ = rt
                    .lua
                    .load("pcall(function() error('[LuaAppDiag] env-self-test') end)")
                    .set_environment(env)
                    .exec();
            }
            // Diag v4: Roblox-compiled bytecode resolves pcall/xpcall
            // fastcalls without consulting the env (v2/v3 wrappers never
            // fired for the real React error), so intercept at the VM
            // line level instead: record the last CorePackages lines on
            // this thread and on every coroutine created afterwards
            // (coroutine.create replaced in _G and shared; the table is
            // frozen, hence a shallow copy). dump_diag_ring warns the
            // tail when the nil-index error surfaces in Output.
            let _ = rt
                .lua
                .load(
                    r#"
                    local ring = {}
                    _G.__rs_luapp_diag_ring = ring
                    local function on_line(_, line)
                        local src = debug.info(2, "s")
                        if src and string.find(src, "CorePackages", 1, true) then
                            ring[#ring + 1] = src .. ":" .. tostring(line)
                            if #ring > 900 then table.remove(ring, 1, 450) end
                        end
                    end
                    debug.sethook(on_line, "l")
                    local co = {}
                    for k, v in pairs(coroutine) do co[k] = v end
                    local _create = coroutine.create
                    co.create = function(f)
                        local t = _create(f)
                        pcall(debug.sethook, t, on_line, "l")
                        return t
                    end
                    coroutine = co
                    if shared then pcall(function() shared.coroutine = co end) end
                    "#,
                )
                .exec();
        }
        crate::runtime::start_core_script(&rt.lua, "LuaAppStarterScript", Ref::none())
            .map_err(|e| crate::runtime::describe_error(&e))?
            .ok_or("UniversalApp has no LuaAppStarterScript entry")?;
        rt.dispatch();
        let gui = Gui::default();
        // Play-mode input (input_inset stays None): InputObject positions
        // in GUI coordinates below the top-bar inset and events in play
        // order — the real client's home is a playing client's CoreGui,
        // and its absolutes are core-safe coordinates (see draw).
        Ok(Self { rt, gui, cam: Camera::default(), vf_active: false, diag_dumped: std::cell::Cell::new(false), age: std::cell::Cell::new(0.0), tree_dumps: std::cell::Cell::new(0) })
    }

    /// The app's Runtime (the editor fires GUI events on it).
    pub fn runtime(&self) -> &Runtime {
        &self.rt
    }

    /// One frame of script time.
    pub fn step(&self, dt: f64) {
        // The frame signals a play session's host dispatches around
        // Runtime::step (rustudio-player's loop). This UI world has no
        // play loop, and undriven Heartbeat froze every Heartbeat-bound
        // system: Rodux's Store flushes on Heartbeat, so store.changed
        // never fired and RoactRodux pages stayed at their mount props
        // (Home sat on LoadingStatePage with Home=Done already in the
        // store). PreAnimation/Stepped before the step,
        // Heartbeat/RenderStepped after, as in play; no physics phases
        // (Pre/PostSimulation) exist here.
        let age = self.age.get() + dt;
        self.age.set(age);
        if let Some(rs) = self.run_service() {
            self.rt.fire(rs, "PreAnimation", vec![mlua::Value::Number(dt)]);
            self.rt
                .fire(rs, "Stepped", vec![mlua::Value::Number(age), mlua::Value::Number(dt)]);
        }
        self.rt.step(dt);
        if let Some(rs) = self.run_service() {
            self.rt.fire(rs, "Heartbeat", vec![mlua::Value::Number(dt)]);
            self.rt.fire(rs, "RenderStepped", vec![mlua::Value::Number(dt)]);
        }
        let dumps = self.tree_dumps.get();
        if (dumps == 0 && age >= 5.0) || (dumps == 1 && age >= 20.0) {
            self.tree_dumps.set(dumps + 1);
            self.dump_coregui_tree();
        }
    }

    fn run_service(&self) -> Option<Ref> {
        let w = self.rt.world_mut()?;
        let d = w.d();
        d.find_child(d.dom.root_ref(), "RunService")
    }

    pub fn dispatch(&self) {
        self.rt.dispatch();
    }

    /// Drains the app world's Output lines (diagnostics for the editor).
    pub fn take_output(&self) -> Vec<(Level, String)> {
        match self.rt.world_mut() {
            Some(mut w) => std::mem::take(&mut w.output),
            None => Vec::new(),
        }
    }

    /// LuaAppDiag v4: warn the tail of the CorePackages line ring (see
    /// the hook install in `new`), once per AppWorld. The home calls
    /// this when the nil-index boot error reaches Output.
    pub fn dump_diag_ring(&self) {
        if self.diag_dumped.replace(true) {
            return;
        }
        let _ = self
            .rt
            .lua
            .load(
                r#"
                local r = _G.__rs_luapp_diag_ring
                if r then
                    local n = #r
                    for i = math.max(1, n - 119), n do
                        warn("[LuaAppRing] " .. r[i])
                    end
                    warn("[LuaAppRing] dump-end total=" .. n)
                end
                "#,
            )
            .exec();
    }

    /// UA-TREE diagnostic: dump the live CoreGui tree (class, name,
    /// absolute box, hidden/enabled flags, text/image) at ~5s and
    /// ~20s after boot. The Home feed stalls silently in
    /// distinguishable ways (a swallowed rejection leaves the
    /// LoadingStatePage mounted; local items never combining
    /// leaves it mounted too; a layout collapse mounts
    /// RefreshScrollingFrame at zero size) and the tree is the
    /// only witness logcat gets. Reading AbsoluteSize lays the
    /// subtree out, as a script read would.
    fn dump_coregui_tree(&self) {
        // [UA-STATE] the captured Rodux store's startup/omni slice (see
        // the devtools hook in new). Before the world borrow below: Lua
        // here would re-enter the appdata the walk is holding.
        let _ = self
            .rt
            .lua
            .load(
                r#"
                pcall(function()
                    local store = _G.__UA_STORE__
                    if not store then
                        local ok, Rodux = pcall(require, game:GetService("CorePackages").Packages.Rodux)
                        if ok then store = Rodux._uaStore end
                    end
                    local s = store and store:getState()
                    if s then
                        local oi = s.Personalization and s.Personalization.OrderedOmniItems and s.Personalization.OrderedOmniItems.Home
                        local omni = s.OmniRecommendations and s.OmniRecommendations.Home
                        local fs = s.Personalization and s.Personalization.FetchStatus
                        local omniFs = fs and fs.OmniRecommendations and fs.OmniRecommendations.Home
                        warn(string.format("[UA-STATE] Home=%s FetchAll=%s omniFetch=%s hasOmni=%s sorts=%s hasLocal=%s allItems=%s",
                            tostring(s.Startup and s.Startup.HomePageDataStatus),
                            tostring(s.Startup and s.Startup.FetchHomePageDataStatusAll),
                            tostring(omniFs),
                            tostring(omni ~= nil),
                            tostring(omni and omni.sorts and #omni.sorts),
                            tostring(oi and oi.hasLocalItems),
                            tostring(oi and oi.allItems and #oi.allItems)))
                    else
                        warn("[UA-STATE] no store captured")
                    end
                end)
                "#,
            )
            .exec();
        fn one_line(s: &str, max: usize) -> String {
            let flat: String = s.chars().map(|c| if c == '\n' { ' ' } else { c }).take(max).collect();
            if s.chars().count() > max { format!("{flat}…") } else { flat }
        }
        fn walk(w: &mut World, r: Ref, depth: usize, lines: &mut Vec<String>, capped: &mut bool) {
            if lines.len() >= 600 {
                *capped = true;
                return;
            }
            if depth > 18 {
                return;
            }
            let (class, name, children) = {
                let d = w.d();
                let Some(inst) = d.dom.get_by_ref(r) else { return };
                (
                    d.class_of(r).as_deref().unwrap_or("?").to_string(),
                    inst.name.clone(),
                    inst.children().to_vec(),
                )
            };
            let mut line = format!("{}{} \"{}\"", "  ".repeat(depth), class, name);
            if rustudio_core::doc::is_a(&class, "GuiObject") || class == "ScreenGui" {
                let b = crate::runtime::ext::abs_now(w, r);
                line += &format!(" abs=({:.0},{:.0})@({:.0},{:.0})", b.size[0], b.size[1], b.pos[0], b.pos[1]);
                if matches!(w.d().prop(r, "Visible"), Some(Variant::Bool(false))) {
                    line += " hidden";
                }
                if class == "ScreenGui" && matches!(w.d().prop(r, "Enabled"), Some(Variant::Bool(false))) {
                    line += " disabled";
                }
            }
            let text: String = match w.d().prop(r, "Text") {
                Some(Variant::String(s)) => s.clone(),
                _ => String::new(),
            };
            let t = one_line(&text, 48);
            if !t.is_empty() {
                line += &format!(" text={t:?}");
            }
            let img: String = match w.d().prop(r, "Image") {
                Some(Variant::String(s)) => s.clone(),
                Some(Variant::ContentId(c)) => c.as_str().to_string(),
                _ => String::new(),
            };
            let img = one_line(&img, 64);
            if !img.is_empty() {
                line += &format!(" image={img}");
            }
            lines.push(line);
            for ch in children {
                walk(w, ch, depth + 1, lines, capped);
            }
        }
        let Some(mut w) = self.rt.world_mut() else { return };
        let Some(core_gui) = w.d().find_child(w.d().dom.root_ref(), "CoreGui") else {
            log::info!("[UA-TREE] no CoreGui service in the app world");
            return;
        };
        let mut lines: Vec<String> = Vec::new();
        let mut capped = false;
        walk(&mut w, core_gui, 0, &mut lines, &mut capped);
        log::info!("[UA-TREE] CoreGui dump at {:.0}s ({} lines{})", self.age.get(), lines.len(), if capped { ", capped" } else { "" });
        for l in lines {
            log::info!("[UA-TREE] {l}");
        }
    }

    /// Place ids LuaApp asked ExperienceService to launch since the
    /// last take (its play button).
    pub fn take_exp_launches(&self) -> Vec<u64> {
        crate::runtime::domains::services::take_exp_launches(&self.rt.lua)
    }

    /// Whether LuaApp called AccountService.MagicLogin since the last take.
    pub fn take_magic_login(&self) -> bool {
        crate::runtime::domains::services::take_magic_login(&self.rt.lua)
    }

    /// The app document's GuiService (GUI event replies address it).
    pub fn gui_service_ref(&self) -> Option<Ref> {
        let w = self.rt.world_mut()?;
        let d = w.d();
        d.find_child(d.dom.root_ref(), "GuiService")
    }

    /// Draws the app's CoreGui (Roots::CoreGui) into `rect`. A
    /// `render_state` lets the walk register ViewportFrames (Catalog
    /// previews); their 3D is rendered by [`AppWorld::render_vfs`].
    pub fn draw(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        rect: egui::Rect,
        store: &mut AssetStore,
        render_state: Option<&egui_wgpu::RenderState>,
    ) {
        let Some(mut w) = self.rt.world_mut() else { return };
        // Feed the real device pixel ratio (DPR) for GuiService:GetResolutionScale()
        // and report logical viewport points in `view_size` — matching `self.gui.draw`'s
        // `rect`, `gui_rect`, `GetSafeZoneOffsets` (device_safe_insets), and
        // `widgets_ui`. Passing physical pixels (`rect * ppp`) caused Camera.ViewportSize
        // and CW/ViewportManager to read 1080+ wide on phones and select tablet mode.
        let ppp = ctx.pixels_per_point();
        crate::gui::set_resolution_scale(ppp);
        w.input.view_size = [rect.width(), rect.height()];
        self.gui.sync_roots(w.dm());
        self.gui.draw(
            ctx,
            painter,
            DrawIn {
                render_state,
                doc: w.d(),
                cam: &self.cam,
                rect,
                store,
                doc_dir: None,
                playing: true,
                fixed_step: false,
                roots: Roots::CoreGui,
            },
        );
        // The play loop installs the drawn layout and fires the
        // AbsoluteSize / AbsolutePosition / AbsoluteCanvasSize changes
        // after every draw (play.rs); the app world must too, or
        // signal-bound sizes stay at their initial bindings forever
        // (LuaApp's NavigationTab reads Contents.AbsoluteSize's signal:
        // the buttons sat at 0x0) and carousels/grids never resize from
        // AbsoluteCanvasSize. Events queue onto the runtime; home.rs's
        // dispatch delivers them this frame.
        w.input.gui_layout = self.gui.layout.clone();
        drop(w);
        let _ = crate::runtime::ext::fire_layout_changes(&self.rt.lua);
    }

    /// Renders the ViewportFrames the last draw walked (LuaApp's
    /// Catalog/avatar 3D previews) through the shared renderer.
    /// Returns false — with no GPU work — when the frame contained
    /// none, so the 3D pipeline stays idle everywhere else in the
    /// app. Textures composite on the next draw, as in game_view.
    pub fn render_vfs(
        &mut self,
        renderer: &mut rustudio_render::render::Renderer,
        rs: &egui_wgpu::RenderState,
    ) -> bool {
        let Some(w) = self.rt.world_mut() else {
            self.vf_active = false;
            return false;
        };
        let reqs = self.gui.vf_requests(w.d());
        if reqs.is_empty() {
            self.vf_active = false;
            return false;
        }
        renderer.render_viewport_frames(rs, &reqs);
        self.gui.set_vf_textures(|vf| renderer.vf_texture(vf));
        self.vf_active = true;
        true
    }

    /// Whether the last [`AppWorld::render_vfs`] rendered any 3D.
    pub fn uses_3d(&self) -> bool {
        self.vf_active
    }

    /// Feeds the pointer/touch over `rect` to the drawn GUI and
    /// returns the events to fire on the app runtime. Call after
    /// [`Self::draw`] (hit shapes come from the last walk).
    pub fn input(&mut self, ctx: &egui::Context, resp: &egui::Response, rect: egui::Rect) -> Vec<crate::gui::GuiEvent> {
        use crate::gui::{GuiTouch, TouchState};
        // The frame's fingers first, as in the play view (game_view):
        // touch_input tracks each finger (press, ScrollDrag + fling,
        // Click/Activated on lift, TouchTap) and clears the shared
        // pressed state. The egui pointer path alone drops the release:
        // egui reports no hover position once a touch lifts, so its
        // PointerButton release was skipped — buttons stayed glowing
        // (GuiState Press forever) with no Click/Activated, and
        // ScrollingFrames had no finger drag (wheel only). egui
        // synthesizes no PointerButton for touches in this backend, so
        // the two paths don't double-fire (play runs both likewise);
        // touch_input's TouchOuts (camera routing) have no use here.
        let touches: Vec<GuiTouch> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Touch { id, phase, pos, .. } => Some(GuiTouch {
                        id: id.0,
                        state: match phase {
                            egui::TouchPhase::Start => TouchState::Begin,
                            egui::TouchPhase::Move => TouchState::Change,
                            egui::TouchPhase::End => TouchState::End,
                            egui::TouchPhase::Cancel => TouchState::Cancel,
                        },
                        pos: *pos,
                    }),
                    _ => None,
                })
                .collect()
        });
        if !touches.is_empty() {
            self.gui.touch_input(&touches, rect);
        }
        self.gui.input(ctx, resp, rect);
        std::mem::take(&mut self.gui.events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_untrusted_file_before_decoding() {
        let path = std::env::temp_dir().join(format!("rs-universal-untrusted-{}.rbxm", std::process::id()));
        std::fs::write(&path, b"<roblox! forged").unwrap();
        assert!(prepare_verified(&path).is_err());
        std::fs::remove_file(&path).unwrap();
    }
}
