#pragma once
// Place-ID entry parsing for the player home screen.
// Behaviour spec: parse_place_id in crates/rustudio-player/src/live_join.rs
// (plain number, /games/<id>/ link, or placeId=<id> query). The home screen
// is place-ID join only, per the client scope.
#include <cstdint>
#include <optional>
#include <string_view>

namespace rove {
std::optional<uint64_t> parsePlaceId(std::string_view text);
} // namespace rove
