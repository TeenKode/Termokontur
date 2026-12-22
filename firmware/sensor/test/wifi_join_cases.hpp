#pragma once
#include "wifi_join.hpp"
#include <cassert>
#include <utility>
#include <vector>

namespace wifi_join_test {
using namespace sensor::wifi;
constexpr int64_t never = INT64_MAX;
struct Attempt {
  int64_t down = never, assoc = never, ip = never;
  bool accepted = true;
};
struct Fixture {
  std::vector<Attempt> script;
  std::vector<int64_t> starts, dhcp_ends;
  std::vector<Phase> failures;
  int64_t clock = 0, cancel_at = never;
  int resets = 0;
  bool resets_ok = true;
  explicit Fixture(std::vector<Attempt> s) : script(std::move(s)) {}
  int64_t now() const { return clock; }
  bool cancelled() const { return clock >= cancel_at; }
  const Attempt &active() const { return script[std::min(script.size(), starts.size()) - 1]; }
  bool connect(unsigned n, int64_t end) {
    assert(clock < end && !cancelled() && n == starts.size() + 1);
    starts.push_back(clock);
    return active().accepted;
  }
  Link link() const {
    const auto elapsed = now() - starts.back();
    const auto &a = active();
    if (elapsed >= a.down) return Link::disconnected;
    if (elapsed >= a.ip) return Link::ipv4;
    if (elapsed >= a.assoc) return Link::associated;
    return Link::waiting;
  }
  void wait_until(int64_t end) { assert(end >= clock); clock = std::min(end, cancel_at); }
  void dhcp(unsigned, int64_t end) { dhcp_ends.push_back(end); }
  void failed(unsigned, Phase phase) { failures.push_back(phase); }
  bool retire(int64_t end) { assert(now() < end && !cancelled()); ++resets; return resets_ok; }
};

inline void run() {
  const auto boot_end = initial_end(0, 120 * second);
  assert(boot_end == 108 * second);
  const auto battery_end = initial_end(0, 45 * second);
  assert(battery_end == 33750000);
  assert(initial_end(500, 400) == 400);
  assert(initial_end(second, 2 * second) == 1750000);
  assert(reconnect_end(0, 120 * second) == 6 * second);
  assert(reconnect_end(second, 4 * second) == 2500000);

  // 2/205/2 are disconnects before an IP, not three exhausted windows.
  // Attempt four associates late, then takes another 21 s to obtain a lease.
  Fixture delayed({{1500000}, {1500000}, {1500000}, {never, 13 * second, 34 * second}});
  assert(join(delayed, boot_end) == Result::ready);
  assert((delayed.starts == std::vector<int64_t>{0, 2250000, 5250000, 9750000}));
  assert(delayed.now() == 43750000 && delayed.resets == 0);
  assert(delayed.dhcp_ends.size() == 1 && delayed.failures.size() == 3);
  assert(delayed.dhcp_ends[0] == delayed.starts[3] + 43 * second);

  Fixture silent({{}, {never, second}, {never, 0, second}});
  assert(join(silent, boot_end) == Result::ready);
  assert((silent.failures == std::vector<Phase>{Phase::association, Phase::dhcp}));
  assert(silent.resets == 2 && silent.starts[1] == 15750000 && silent.starts[2] == 48250000);

  Fixture endless({{0}});
  assert(join(endless, battery_end) == Result::expired);
  assert(endless.starts.size() > 3 && endless.starts.size() < 12 && endless.now() <= battery_end);
  for (size_t i = 1; i < endless.starts.size(); ++i)
    assert(endless.starts[i] - endless.starts[i-1] == backoff(static_cast<unsigned>(i)));

  for (int64_t cancel_at : {500000LL, 2000000LL, 15000000LL}) {
    Fixture cancelled({{second}, {never, second}});
    cancelled.cancel_at = cancel_at;
    assert(join(cancelled, boot_end) == Result::cancelled);
    assert(cancelled.now() == cancel_at && cancelled.resets == 0);
  }
  assert(!power_ok(true, false, false) && !power_ok(true, true, true));
  assert(!power_ok(false, true, false) && power_ok(false, true, true));
  assert(power_ok(false, false, false));

  Fixture wait_dhcp({{never, second, 7 * second}});
  const auto short_end = reconnect_end(0, 60 * second);
  assert(join(wait_dhcp, short_end) == Result::expired);
  assert(wait_dhcp.starts.size() == 1 && wait_dhcp.now() == short_end);
  assert(wait_dhcp.dhcp_ends[0] == short_end && wait_dhcp.resets == 0);

  Fixture rejected({{never, never, never, false}, {never, 0, 100000}});
  assert(join(rejected, 6 * second) == Result::ready && rejected.starts.size() == 2);
  Fixture expired({{never, 0, second}});
  assert(join(expired, 0) == Result::expired && expired.starts.empty());
  assert(join(expired, second) == Result::expired && expired.now() == second);
  Fixture undrained({{}});
  undrained.resets_ok = false;
  assert(join(undrained, boot_end) == Result::reset_failed && undrained.starts.size() == 1);
}
} // namespace wifi_join_test
