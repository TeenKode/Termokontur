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
  unsigned reason = 2;
};
struct Fixture {
  std::vector<Attempt> script;
  std::vector<int64_t> starts, dhcp_ends;
  std::vector<Phase> failures;
  std::vector<Scan> scans;
  int64_t clock = 0, cancel_at = never;
  int resets = 0;
  bool resets_ok = true;
  explicit Fixture(std::vector<Attempt> s) : script(std::move(s)) {}
  int64_t now() const { return clock; }
  bool cancelled() const { return clock >= cancel_at; }
  const Attempt &active() const { return script[std::min(script.size(), starts.size()) - 1]; }
  bool connect(unsigned n, int64_t end, Scan scan) {
    scans.push_back(scan);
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
  Loss failed(unsigned, Phase phase, bool, bool) {
    failures.push_back(phase);
    return {active().reason, active().assoc <= now() - starts.back()};
  }
  bool retire(int64_t end) { assert(now() < end && !cancelled()); ++resets; return resets_ok; }
};

// Driver-contract fixture, not a replacement AP selection algorithm: IDF
// owns the scan, the threshold filter and sorting. Check which scan mode the
// real join loop requests for differing AP topologies and failure histories.
struct AirFixture : Fixture {
  struct AP { int signal; bool matches, eligible, serves; };
  std::vector<AP> air;
  std::vector<int> chosen;
  Attempt current;
  explicit AirFixture(std::vector<AP> a) : Fixture({{}}), air(std::move(a)) {}
  bool connect(unsigned n,int64_t end,Scan mode) {
    Fixture::connect(n,end,mode);
    int best=-1;
    for (size_t i=0;i<air.size();++i) {
      if (!air[i].matches || !air[i].eligible) continue;
      if (best<0 || air[i].signal>air[best].signal) best=static_cast<int>(i);
      if (mode==Scan::fast) break;
    }
    chosen.push_back(best);
    current = best>=0 && air[best].serves ? Attempt{never,second,2*second} : Attempt{second};
    return true;
  }
  Link link() const {
    const auto age=now()-starts.back();
    return age>=current.down ? Link::disconnected : age>=current.ip ? Link::ipv4 :
           age>=current.assoc ? Link::associated : Link::waiting;
  }
};
inline void scan_tests() {
  const auto budget=initial_end(0,120*second);
  AirFixture multi({{-76,true,true,false},{-18,true,false,true},{-12,false,true,true},{-54,true,true,true}});
  assert(join(multi,budget)==Result::ready);
  assert((multi.scans==std::vector<Scan>{Scan::fast,Scan::fast,Scan::all}));
  assert((multi.chosen==std::vector<int>{0,0,3}));
  assert(multi.resets==0);
  AirFixture single({{-61,true,true,true}});
  assert(join(single,budget)==Result::ready && single.scans.size()==1 && single.scans[0]==Scan::fast);

  for (unsigned r:{2U,15U,39U,205U}) {
    Fixture recovery({{second,never,never,true,r},{second,never,never,true,r},{never,second,2*second}});
    assert(join(recovery,budget)==Result::ready && recovery.scans[2]==Scan::all);
  }
  for (unsigned r:{8U,202U,210U,211U,212U,245U}) {
    Fixture excluded({{second,never,never,true,r},{second,never,never,true,r},{never,second,2*second}});
    assert(join(excluded,budget)==Result::ready && excluded.scans[2]==Scan::fast);
  }
  Fixture stable_loss({{second,500000},{second,500000},{never,second,2*second}});
  assert(join(stable_loss,budget)==Result::ready && stable_loss.scans[2]==Scan::fast);
  Fixture short_window({{100000}});
  assert(join(short_window,reconnect_end(0,budget))==Result::expired);
  assert(std::count(short_window.scans.begin(),short_window.scans.end(),Scan::all)==0);
  Fixture capped({{500000}});
  assert(join(capped,budget)==Result::expired && capped.now()<=budget);
  std::vector<int64_t> full;
  for (size_t i=0;i<capped.scans.size();++i)
    if (capped.scans[i]==Scan::all) full.push_back(capped.starts[i]);
  assert(full.size()==2 && full[1]-full[0]>=20*second);
  Fixture aborted({{second},{second},{}});
  aborted.cancel_at=6*second;
  assert(join(aborted,budget)==Result::cancelled && aborted.now()==aborted.cancel_at);
  assert(aborted.scans.back()==Scan::all && aborted.resets==0);

  Selection s;s.failed(true,true,false,{39,false});s.failed(true,true,false,{205,false});
  assert(s.choose(0,8000000-1)==Scan::fast);assert(s.choose(0,8000000)==Scan::all);
  AttemptTrace t;
  assert(!t.ipv4());t.begin(1,20);assert(!t.ipv4());
  assert(t.associate(1,3) && t.disconnect(39,1) && t.channel==3 && t.had_link);
  assert(!t.ipv4() && !t.associate(1,3) && !t.disconnect(8,1) && t.reason==39);
  t.begin(2,50);assert(!t.had_link && !t.ipv4() && !t.got_ip && !t.channel && !t.reason);
  assert(t.associate(1,3) && t.ipv4() && t.disconnect(8,2) && !t.channel);
  ApAliases aliases;
  uint8_t a[6]{2,0,0,0,0,1}, invalid[6]{};
  assert(aliases.alias(a)==1 && aliases.alias(invalid)==0 && aliases.alias(nullptr)==0);
  for (unsigned i=2;i<=9;++i) { a[5]=i;assert(aliases.alias(a)==(i<=8?i:0)); }
  a[5]=1;assert(aliases.alias(a)==1);ApAliases another_boot;a[5]=2;assert(another_boot.alias(a)==1);
}

inline void run() {
  scan_tests();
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
