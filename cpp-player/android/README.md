# Android shell — milestone m2 (not started)

Planned, deliberately not stubbed as working:
- NDK + CMake build of ../src core as a shared lib, NativeActivity entry,
  ANativeWindow surface, touch events fed into InputRouter as-is.
- Native home: sign-in entry, place-ID field (parsePlaceId), graphics
  settings (resolution scale), Fullscreen toggle.
- Vulkan via the system libvulkan (Android loader): clear + first
  render-list draw. No bundled/custom drivers.
- Package id dev.rove.player (replaces the Rust v9 APK on device when
  it eventually ships; v9 stays the fallback until then).
- CI: new branch only; do not merge to rove-player-playable until an
  artifact is downloaded and verified (same guard as the Rust line).
