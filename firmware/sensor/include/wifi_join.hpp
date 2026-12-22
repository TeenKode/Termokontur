#pragma once
#include <algorithm>
#include <cstdint>
#include "wifi_ap_policy.hpp"

namespace sensor::wifi {
constexpr int64_t second = 1000000;
// All times are monotonic microseconds. Leave at most one HTTPS attempt for
// the rest of the cycle; very short configured budgets still get a first try.
inline int64_t initial_end(int64_t now, int64_t radio_end) {
  const auto left = std::max<int64_t>(0, radio_end - now);
  return radio_end - std::min(12 * second, left / 4);
}
inline int64_t reconnect_end(int64_t now, int64_t radio_end) {
  return std::min(radio_end - 1500000, now + 6 * second);
}
enum class Link { waiting, associated, ipv4, disconnected };
enum class Phase { association, dhcp };
enum class Result { ready, expired, cancelled, reset_failed };
inline int64_t backoff(unsigned attempt) {
  return std::min<int64_t>(5 * second, 750000LL << std::min(attempt - 1, 3U));
}
inline bool power_ok(bool charging, bool needs_usb, bool usb_connected) {
  return !charging && (!needs_usb || usb_connected);
}

// The IDF adapter and deterministic host fixture run this same loop. An early
// disconnect ends only the current attempt; the driver's connect task is
// already idle then. Only a silent timeout requires retiring a live attempt.
template<class IO>
Result join(IO &io, int64_t end) {
  constexpr auto association = 15 * second, dhcp = 30 * second;
  unsigned attempt = 0;
  Selection selection;
  while (io.now() < end && !io.cancelled()) {
    const auto start = io.now();
    if (attempt && end - start < second) break;
    const bool accepted = io.connect(++attempt, end, selection.choose(start,end));
    auto phase = Phase::association;
    auto phase_end = std::min(end, start + association);
    bool pending = accepted;
    while (pending && !io.cancelled() && io.now() < end) {
      const auto now = io.now();
      const auto link = io.link();
      if (link == Link::disconnected) { pending = false; break; }
      if (link == Link::ipv4) return Result::ready;
      if (link == Link::associated && phase != Phase::dhcp) {
        phase = Phase::dhcp;
        phase_end = std::min(end, now + dhcp);
        io.dhcp(attempt, phase_end);
      }
      if (now >= phase_end) break;
      io.wait_until(std::min(phase_end, now + 50000));
    }
    if (io.cancelled()) return Result::cancelled;
    const Loss loss = io.failed(attempt, phase, accepted, pending);
    selection.failed(accepted,phase == Phase::association,pending,loss);
    if (end - io.now() < second) break;
    if (pending && !io.retire(end))
      return io.cancelled() ? Result::cancelled :
             io.now() >= end ? Result::expired : Result::reset_failed;
    const auto next = io.now() + backoff(attempt);
    if (end - next < second) break;
    io.wait_until(next);
  }
  return io.cancelled() ? Result::cancelled : Result::expired;
}
} // namespace sensor::wifi
