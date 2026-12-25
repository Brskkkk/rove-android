#pragma once
// Place-ID home entry (milestone m7): digit buffer + on-screen keypad
// layout/hit-test. While the session is Idle/Failed the shell draws
// this keypad and routes touches here first; Join submits through
// parsePlaceId (the same forms the Rust home accepted) and the shell
// issues PlayerSession::joinPlace with the parsed id. Place-ID-only
// entry, per the client scope: no Studio, no place browser.
#include "roveplayer/gui.hpp"
#include "roveplayer/place_id.hpp"
#include <cstdint>
#include <optional>
#include <string>
#include <vector>

namespace rove {

class PlaceEntry {
public:
    static constexpr size_t kMaxDigits = 20;
    bool appendDigit(char d);   // false if not a digit or buffer full
    void backspace();
    void clear();               // clears text and error
    bool submit(uint64_t& placeIdOut);  // false sets error()
    bool canJoin() const { return parsed().has_value(); }
    std::optional<uint64_t> parsed() const;
    const std::string& text() const { return text_; }
    const std::string& error() const { return error_; }
private:
    std::string text_;   // digits only
    std::string error_;
};

struct EntryKey {
    enum class Kind { Digit, Clear, Backspace, Join } kind;
    char digit = 0;          // '0'..'9' when kind == Digit
    std::string label;       // "1".."9", "CLR", "0", "DEL", "JOIN"
    Rect rect{};             // viewport pixels
};

// Display strip (entered digits) sits above the key grid.
Rect placeEntryDisplayRect(double vw, double vh);
// Rows: 1 2 3 / 4 5 6 / 7 8 9 / CLR 0 DEL / JOIN (wide). 13 keys.
std::vector<EntryKey> placeEntryLayout(double vw, double vh);
const EntryKey* hitPlaceEntryKey(const std::vector<EntryKey>& keys, double x, double y);
// Applies one keypress. Returns true iff it submitted a valid join
// (joinedPlaceOut set); an invalid Join sets entry.error() instead.
bool applyPlaceEntryKey(PlaceEntry& entry, const EntryKey& key, uint64_t& joinedPlaceOut);

} // namespace rove
