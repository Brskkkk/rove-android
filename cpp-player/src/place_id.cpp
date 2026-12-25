#include "roveplayer/place_id.hpp"
#include <cctype>

namespace rove {
namespace {
std::optional<uint64_t> digitsAt(std::string_view s, size_t pos) {
    uint64_t n = 0; bool any = false;
    while (pos < s.size() && std::isdigit(static_cast<unsigned char>(s[pos]))) {
        n = n * 10 + static_cast<uint64_t>(s[pos] - '0'); any = true; ++pos;
    }
    return any ? std::optional<uint64_t>(n) : std::nullopt;
}
bool allDigits(std::string_view t) {
    if (t.empty()) return false;
    for (char c : t) if (!std::isdigit(static_cast<unsigned char>(c))) return false;
    return true;
}
} // namespace
std::optional<uint64_t> parsePlaceId(std::string_view text) {
    size_t b = 0, e = text.size();
    while (b < e && std::isspace(static_cast<unsigned char>(text[b]))) ++b;
    while (e > b && std::isspace(static_cast<unsigned char>(text[e - 1]))) --e;
    std::string_view t = text.substr(b, e - b);
    if (allDigits(t)) { auto n = digitsAt(t, 0); if (n && *n > 0) return n; }
    const std::string_view games = "/games/";
    if (size_t i = t.find(games); i != std::string_view::npos) return digitsAt(t, i + games.size());
    for (auto key : {"placeId=", "placeid=", "PlaceId="}) {
        std::string_view k(key);
        if (size_t i = t.find(k); i != std::string_view::npos) return digitsAt(t, i + k.size());
    }
    return std::nullopt;
}
} // namespace rove
