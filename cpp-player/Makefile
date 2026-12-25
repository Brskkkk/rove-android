# Default to clang++ (verified toolchain); ?= alone does not override
# make's built-in CXX=g++ (origin 'default').
ifeq ($(origin CXX),default)
CXX := clang++
endif
CXXFLAGS ?= -std=c++17 -O2 -Wall -Wextra -Werror -Iinclude
SRC := $(wildcard src/*.cpp)
LIB_SRC := $(filter-out src/main.cpp,$(SRC))
# Vendored C++ Luau (repo-relative: <repo>/rove/vendor/luau, MIT),
# compiled straight into the client as a static archive (m8a).
LUAU_ROOT := ../rove/vendor/luau
LUAU_SRC := $(wildcard $(LUAU_ROOT)/*/src/*.cpp)
LUAU_INC := $(foreach d,VM Compiler Ast Common Bytecode Config,-I$(LUAU_ROOT)/$(d)/include)
LUAU_OBJ := $(patsubst $(LUAU_ROOT)/%.cpp,build/luau/%.o,$(LUAU_SRC))
all: build/demo build/test_player
build/luau.a: $(LUAU_OBJ)
	$(AR) rcs $@ $(LUAU_OBJ)
build/luau/%.o: $(LUAU_ROOT)/%.cpp
	mkdir -p $(dir $@) && $(CXX) -std=c++17 -O2 -w $(LUAU_INC) -c -o $@ $<
build/demo: src/main.cpp $(LIB_SRC) build/luau.a $(wildcard include/roveplayer/*.hpp)
	mkdir -p build && $(CXX) $(CXXFLAGS) $(LUAU_INC) -o $@ src/main.cpp $(LIB_SRC) build/luau.a -lz -pthread
build/test_player: tests/test_main.cpp $(LIB_SRC) build/luau.a $(wildcard include/roveplayer/*.hpp)
	mkdir -p build && $(CXX) $(CXXFLAGS) $(LUAU_INC) -o $@ tests/test_main.cpp $(LIB_SRC) build/luau.a -lz -pthread
test: build/test_player build/demo
	./build/test_player
	./build/demo
clean:
	rm -rf build
.PHONY: all test clean
