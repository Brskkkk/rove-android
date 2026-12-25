#include "roveplayer/place_entry.hpp"
#include <algorithm>
#include <cctype>

namespace rove {

bool PlaceEntry::appendDigit(char d) {
    if (!std::isdigit(static_cast<unsigned char>(d))) return false;
    if (text_.size() >= kMaxDigits) return false;
    text_.push_back(d);
    error_.clear();
    return true;
}
void PlaceEntry::backspace() {
    if (!text_.empty()) text_.pop_back();
    error_.clear();
}
void PlaceEntry::clear() {
    text_.clear();
    error_.clear();
}
std::optional<uint64_t> PlaceEntry::parsed() const {
    return parsePlaceId(text_);
}
bool PlaceEntry::submit(uint64_t& placeIdOut) {
    auto p = parsed();
    if (!p) {
        error_ = "enter a place id";
        return false;
    }
    placeIdOut = *p;
    error_.clear();
    return true;
}

Rect placeEntryDisplayRect(double vw, double vh) {
    double panelW = std::min(360.0, std::max(180.0, vw * 0.45));
    double x = (vw - panelW) / 2.0;
    double h = std::max(36.0, vh * 0.10);
    return {x, vh * 0.10, panelW, h};
}

std::vector<EntryKey> placeEntryLayout(double vw, double vh) {
    Rect disp = placeEntryDisplayRect(vw, vh);
    const double gap = 8.0;
    double top = disp.y + disp.h + 12.0;
    double availH = std::max(0.0, vh * 0.92 - top);
    double rowH = std::clamp((availH - 4 * gap) / 5.0, 30.0, 72.0);
    double colW = (disp.w - 2 * gap) / 3.0;
    std::vector<EntryKey> keys;
    auto addKey = [&](EntryKey::Kind kind, char digit, const char* label,
                      int col, int spanCols, int row) {
        EntryKey k;
        k.kind = kind;
        k.digit = digit;
        k.label = label;
        double w = colW * spanCols + gap * (spanCols - 1);
        k.rect = {disp.x + col * (colW + gap), top + row * (rowH + gap), w, rowH};
        keys.push_back(std::move(k));
    };
    const char* rows[3] = {"123", "456", "789"};
    for (int r = 0; r < 3; ++r)
        for (int c = 0; c < 3; ++c) {
            char d = rows[r][c];
            addKey(EntryKey::Kind::Digit, d, std::string(1, d).c_str(), c, 1, r);
        }
    addKey(EntryKey::Kind::Clear, 0, "CLR", 0, 1, 3);
    addKey(EntryKey::Kind::Digit, '0', "0", 1, 1, 3);
    addKey(EntryKey::Kind::Backspace, 0, "DEL", 2, 1, 3);
    addKey(EntryKey::Kind::Join, 0, "JOIN", 0, 3, 4);
    return keys;
}

const EntryKey* hitPlaceEntryKey(const std::vector<EntryKey>& keys, double x, double y) {
    for (const auto& k : keys) if (k.rect.contains(x, y)) return &k;
    return nullptr;
}

bool applyPlaceEntryKey(PlaceEntry& entry, const EntryKey& key, uint64_t& joinedPlaceOut) {
    switch (key.kind) {
        case EntryKey::Kind::Digit: entry.appendDigit(key.digit); return false;
        case EntryKey::Kind::Clear: entry.clear(); return false;
        case EntryKey::Kind::Backspace: entry.backspace(); return false;
        case EntryKey::Kind::Join: return entry.submit(joinedPlaceOut);
    }
    return false;
}

} // namespace rove
