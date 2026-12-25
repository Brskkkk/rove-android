#include "roveplayer/session.hpp"

namespace rove {
bool PlayerSession::connectTarget(const JoinTarget& target, std::string& error) {
    if (!transport_.connect(target, settings_.cookieRef, error)) {
        state_ = State::Failed;
        lastError_ = error;
        return false;
    }
    currentPlace_ = target.placeId;
    state_ = State::Playing;
    lastError_.clear();
    return true;
}

bool PlayerSession::joinPlace(uint64_t placeId, std::string& error) {
    if (placeId == 0) { error = "Enter a place ID first."; return false; }
    if (state_ == State::Playing || state_ == State::Joining) {
        error = "Stop the current session before joining another place.";
        return false;
    }
    teleportRejoins_ = 0;   // fresh manual join resets the rejoin bound (v9 rule)
    teardownPlace();
    state_ = State::Joining;
    return connectTarget(JoinTarget::place(placeId), error);
}

void PlayerSession::teardownPlace() {
    transport_.disconnect();
    world_ = World{};
    queue_.clear();
    applier_.resetSeq();
    ++gpuGeneration_;
    ++teardowns_;
}

bool PlayerSession::handleTeleport(const Redirect& redirect, std::string& error) {
    if (state_ != State::Playing && state_ != State::Joining && state_ != State::Teleporting) {
        ++ignoredRedirects_;
        return false;
    }
    uint64_t targetPlace = redirect.placeId != 0 ? redirect.placeId : currentPlace_;
    if (targetPlace == 0) { ++ignoredRedirects_; return false; }
    if (teleportRejoins_ >= kMaxTeleportRejoins) {
        error = "teleport rejoin limit reached; leaving place";
        lastError_ = error;
        transport_.disconnect();
        state_ = State::Failed;
        return false;
    }
    // Same place + a new reserved code is the sea-switch shape: still a
    // teleport join with a fresh ticket, exactly like a cross-place one.
    JoinTarget target = JoinTarget::teleport(targetPlace, redirect.reservedServerAccessCode);
    teardownPlace();              // old world/seq/GPU buffers die here
    state_ = State::Teleporting;
    ++teleportRejoins_;
    return connectTarget(target, error);
}

void PlayerSession::frame(long budgetMicros) {
    auto events = transport_.poll();
    if (!events) return;
    for (auto& batch : events->batches) queue_.push_back(std::move(batch));
    if (!queue_.empty()) applier_.drain(queue_, budgetMicros);
    if (events->redirect) {
        std::string error;
        handleTeleport(*events->redirect, error);
    }
}

void PlayerSession::leave() {
    transport_.disconnect();
    queue_.clear();
    state_ = State::Idle;
    currentPlace_ = 0;
}

std::string PlayerSession::statusLine() const {
    std::string s = "place " + std::to_string(currentPlace_);
    if (state_ == State::Teleporting) s += " · teleporting";
    if (teleportRejoins_ > 0) s += " · rejoins " + std::to_string(teleportRejoins_);
    if (!lastError_.empty()) s += " · " + lastError_;
    return s;
}
} // namespace rove
