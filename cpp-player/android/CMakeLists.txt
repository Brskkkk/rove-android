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
add_library(roveplayer SHARED
  ../src/place_id.cpp ../src/instance.cpp ../src/replication.cpp
  ../src/join_target.cpp ../src/camera.cpp ../src/gui.cpp ../src/input.cpp
  ../src/render_list.cpp ../src/bridge.cpp ../src/session.cpp
  ../src/json.cpp ../src/replication_json.cpp ../src/place_entry.cpp
  bridge_native.cpp main_android.cpp)
target_include_directories(roveplayer PRIVATE ../include)
target_compile_options(roveplayer PRIVATE -Wall -Wextra -Werror)
target_link_libraries(roveplayer native_app_glue android log vulkan)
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
