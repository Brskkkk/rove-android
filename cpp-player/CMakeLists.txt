cmake_minimum_required(VERSION 3.16)
project(rove_cpp_player CXX)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
# Vendored C++ Luau (repo-relative <repo>/rove/vendor/luau, MIT), compiled
# straight into the core (m8a). Mirrors the Makefile / Android builds.
file(GLOB LUAU_SOURCES "${CMAKE_CURRENT_SOURCE_DIR}/../rove/vendor/luau/*/src/*.cpp")
add_library(luau_vendor OBJECT ${LUAU_SOURCES})
foreach(_luau_inc VM Compiler Ast Common Bytecode Config)
  target_include_directories(luau_vendor PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/../rove/vendor/luau/${_luau_inc}/include")
endforeach()
target_compile_options(luau_vendor PRIVATE -w)
add_library(rove_player_core
  src/place_id.cpp src/instance.cpp src/replication.cpp src/join_target.cpp
  src/camera.cpp src/gui.cpp src/input.cpp src/render_list.cpp
  src/bridge.cpp src/session.cpp src/json.cpp src/replication_json.cpp
  src/place_entry.cpp src/luau_vm.cpp src/character.cpp src/player_scripts.cpp src/assets.cpp
  $<TARGET_OBJECTS:luau_vendor>)
target_include_directories(rove_player_core PUBLIC include)
foreach(_luau_inc VM Compiler Ast Common Bytecode Config)
  target_include_directories(rove_player_core PUBLIC "${CMAKE_CURRENT_SOURCE_DIR}/../rove/vendor/luau/${_luau_inc}/include")
endforeach()
target_compile_options(rove_player_core PRIVATE -Wall -Wextra -Werror)
find_package(Threads REQUIRED)
find_package(ZLIB REQUIRED)
target_link_libraries(rove_player_core PUBLIC ZLIB::ZLIB Threads::Threads)
include(FindThreads)
add_executable(rove_player_demo src/main.cpp)
target_link_libraries(rove_player_demo PRIVATE rove_player_core)
enable_testing()
add_executable(test_player tests/test_main.cpp)
target_link_libraries(test_player PRIVATE rove_player_core)
add_test(NAME player_core COMMAND test_player)
