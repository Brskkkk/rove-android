cmake_minimum_required(VERSION 3.16)
project(rove_cpp_player CXX)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
add_library(rove_player_core
  src/place_id.cpp src/instance.cpp src/replication.cpp src/join_target.cpp
  src/camera.cpp src/gui.cpp src/input.cpp src/render_list.cpp
  src/bridge.cpp src/session.cpp)
target_include_directories(rove_player_core PUBLIC include)
target_compile_options(rove_player_core PRIVATE -Wall -Wextra -Werror)
add_executable(rove_player_demo src/main.cpp)
target_link_libraries(rove_player_demo PRIVATE rove_player_core)
enable_testing()
add_executable(test_player tests/test_main.cpp)
target_link_libraries(test_player PRIVATE rove_player_core)
add_test(NAME player_core COMMAND test_player)
