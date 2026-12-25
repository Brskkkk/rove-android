CXX ?= clang++
CXXFLAGS ?= -std=c++17 -O2 -Wall -Wextra -Werror -Iinclude
SRC := $(wildcard src/*.cpp)
LIB_SRC := $(filter-out src/main.cpp,$(SRC))
all: build/demo build/test_player
build/demo: src/main.cpp $(LIB_SRC) $(wildcard include/roveplayer/*.hpp)
	mkdir -p build && $(CXX) $(CXXFLAGS) -o $@ src/main.cpp $(LIB_SRC)
build/test_player: tests/test_main.cpp $(LIB_SRC) $(wildcard include/roveplayer/*.hpp)
	mkdir -p build && $(CXX) $(CXXFLAGS) -o $@ tests/test_main.cpp $(LIB_SRC)
test: build/test_player build/demo
	./build/test_player
	./build/demo
clean:
	rm -rf build
.PHONY: all test clean
