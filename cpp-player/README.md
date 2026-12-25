# rove cpp-player (focused C++ client, milestone m1)

A from-scratch C++ player core, using the Rustudio/Rove Rust tree only as
a behaviour spec. See ARCHITECTURE.md for the cut-list and module map.

Status: m1 host core only. It builds a live instance world from ordered
replication batches, routes touch to GUI/camera/joystick, orbits the
camera, shapes join/teleport requests, and builds a culled draw list.
It cannot join a server, run Luau, or draw on a phone yet — those
the Rust bridge (bridge.rs, existing Rove networking as-is) is the transport; NullTransport/NullVm fail honestly only where nothing is linked.

Build + test (host, no dependencies beyond a C++17 compiler):
  make test        # clang++/g++, -Wall -Wextra -Werror; runs tests + demo
  make demo        # same, demo only via build/demo

Layout: include/roveplayer/*.hpp (interfaces), src/*.cpp (core),
tests/test_main.cpp (66 checks), src/main.cpp (host demo scenario).
CMakeLists.txt mirrors the Makefile for IDE/CI use (not exercised here;
no cmake on the build host).
