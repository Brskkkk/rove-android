cmake_minimum_required(VERSION 3.18)
project(roveplayer_android C CXX)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
# Vulkan-only rendering: this target links the system Vulkan loader
# (libvulkan.so from the device) and nothing else for graphics.
if(NOT ANDROID_NDK)
  if(DEFINED ENV{ANDROID_NDK_ROOT})
    set(ANDROID_NDK $ENV{ANDROID_NDK_ROOT})
  elseif(DEFINED ENV{ANDROID_NDK_HOME})
    set(ANDROID_NDK $ENV{ANDROID_NDK_HOME})
  elseif(DEFINED ANDROID_NDK_ROOT)
    set(ANDROID_NDK ${ANDROID_NDK_ROOT})
  else()
    message(FATAL_ERROR "ANDROID_NDK is required (pass the NDK toolchain file)")
  endif()
endif()
message(STATUS "Using ANDROID_NDK=${ANDROID_NDK}")
# Vendored AOSP native_app_glue (Apache-2.0, see native_app_glue/NOTICE):
# newer NDKs no longer ship this source, so the shell carries its own copy.
add_library(native_app_glue STATIC
  native_app_glue/android_native_app_glue.c)
target_include_directories(native_app_glue PUBLIC native_app_glue)
# Vendored C++ Luau (repo-relative rove/vendor/luau, MIT): the native
# VM compiled into the player (m8a). Globbed because the vendor tree is
# upstream-managed; configure-time listing is stable for a checkout.
file(GLOB LUAU_SOURCES "${CMAKE_CURRENT_SOURCE_DIR}/../../rove/vendor/luau/*/src/*.cpp")
add_library(luau_vendor OBJECT ${LUAU_SOURCES})
foreach(_luau_inc VM Compiler Ast Common Bytecode Config)
  target_include_directories(luau_vendor PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/../../rove/vendor/luau/${_luau_inc}/include")
endforeach()
# Upstream vendor code: warnings inhibited (it does not survive -Werror).
target_compile_options(luau_vendor PRIVATE -w)
add_library(roveplayer SHARED
  ../src/place_id.cpp ../src/instance.cpp ../src/replication.cpp
  ../src/join_target.cpp ../src/camera.cpp ../src/gui.cpp ../src/input.cpp
  ../src/render_list.cpp ../src/bridge.cpp ../src/session.cpp
  ../src/json.cpp ../src/replication_json.cpp ../src/place_entry.cpp
  ../src/luau_vm.cpp ../src/character.cpp ../src/player_scripts.cpp ../src/assets.cpp
  bridge_native.cpp main_android.cpp
  $<TARGET_OBJECTS:luau_vendor>)
target_include_directories(roveplayer PRIVATE ../include)
foreach(_luau_inc VM Compiler Ast Common Bytecode Config)
  target_include_directories(roveplayer PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/../../rove/vendor/luau/${_luau_inc}/include")
endforeach()
target_compile_options(roveplayer PRIVATE -Wall -Wextra -Werror)
target_link_libraries(roveplayer native_app_glue android log vulkan z)
# ANativeActivity_onCreate is the NativeActivity entry point: the
# framework looks it up with dlsym at launch and nothing in our code
# references it, so the linker otherwise never pulls the vendored glue
# archive member and the shipped .so has no entry point at all (the v2
# APK instant-crashed on launch for exactly this: no glue symbols in
# libroveplayer.so, only our own android_main). Force the symbol
# undefined at link time so the glue member is pulled in and exported.
target_link_options(roveplayer PRIVATE "-Wl,-u,ANativeActivity_onCreate")
# Rove bridge (existing Rust networking as-is): CI builds
# librustudio_join.so with --features bridge for aarch64-linux-android,
# renames it librove_bridge.so (SONAME set at Rust link time), and passes
# -DROVE_BRIDGE_SO=<path>. When present it is linked for real, so the
# weak rove_bridge_* symbols in bridge_native.cpp resolve on device.
if(DEFINED ROVE_BRIDGE_SO AND EXISTS "${ROVE_BRIDGE_SO}")
  message(STATUS "Linking Rove bridge library: ${ROVE_BRIDGE_SO}")
  target_link_libraries(roveplayer "${ROVE_BRIDGE_SO}")
else()
  message(WARNING "ROVE_BRIDGE_SO not set/found: building with weak bridge symbols only (connect will fail honestly)")
endif()
