#pragma once
#include <cstdint>

// ESP32-C3's free-running RTC counter and alarm both wrap at 48 bits.
// All intervals are < half a cycle. Code reached by the stub MUST inline:
// neither flash nor libc is available there.
namespace sensor::heartbeat {
#define TK_STUB_INLINE static inline __attribute__((always_inline))
constexpr uint64_t mask = (1ULL << 48) - 1, half = 1ULL << 47;
TK_STUB_INLINE bool valid_period(uint32_t p) { return p == 0 || p == 10 || p == 30; }
struct Setting { uint32_t version, seconds; };
TK_STUB_INLINE uint32_t effective(Setting s, uint32_t version) {
  return s.version == version && valid_period(s.seconds) ? s.seconds : 0;
}
// Called only by the full application, never by the wake stub.
template<class Save>
bool stage(Setting &current, uint32_t version, uint32_t seconds, Save save) {
  if (!valid_period(seconds)) return false;
  if ((!seconds && !current.seconds) ||
      (current.seconds==seconds && current.version==version)) return true;
  const Setting next{version,seconds};
  if (!save(next)) return false;
  current=next;
  return true;
}
struct Plan {
  uint64_t deadline;
  uint32_t total_s, mode_s, period_ticks, check;
};
TK_STUB_INLINE uint32_t seal(const Plan &p) {
  uint32_t v = 0x544b4c32;
  v = (v ^ uint32_t(p.deadline)) * 16777619U;
  v = (v ^ uint32_t(p.deadline >> 32)) * 16777619U;
  v = (v ^ p.total_s) * 16777619U;
  v = (v ^ p.mode_s) * 16777619U;
  return (v ^ p.period_ticks) * 16777619U;
}
TK_STUB_INLINE bool enabled(uint32_t total, uint32_t mode) {
  return mode && valid_period(mode) && total > mode && total <= 604800;
}
TK_STUB_INLINE bool valid(const Plan &p) {
  return enabled(p.total_s,p.mode_s) && p.check == seal(p);
}
TK_STUB_INLINE uint64_t ticks(uint32_t seconds, uint32_t calibration) {
  return ((uint64_t(seconds)*1000000) << 19)/calibration;
}
// Use the alarm actually programmed by IDF, AFTER its deep-sleep clock
// recalibration and overhead correction. Never count nominal wake-ups.
TK_STUB_INLINE bool initialize(Plan &p, uint64_t first_alarm, uint32_t cal) {
  if (!valid(p) || cal < (1u << 19) || cal > (64u << 19)) return false;
  p.period_ticks = uint32_t(ticks(p.mode_s,cal));
  p.deadline = (first_alarm + ticks(p.total_s-p.mode_s,cal)) & mask;
  p.check = seal(p);
  return true;
}
TK_STUB_INLINE uint64_t distance(uint64_t from, uint64_t to) { return (to-from)&mask; }
struct Decision { bool boot, pulse; uint64_t alarm; };
TK_STUB_INLINE Decision step(const Plan &p, bool only_timer, uint64_t now, uint64_t alarm) {
  if (!only_timer || !valid(p) || !p.period_ticks) return {true,false,0};
  const auto left=distance(now,p.deadline), until=distance(now,alarm);
  if (!left || left>=half) return {true,false,0};
  if (until && until<half) return {false,false,until<left ? alarm : p.deadline};
  // No pulse across the real deadline. The guard is at least 78 ms in
  // the faster mode (well beyond the 25 ms pulse).
  const bool pulse=left>(p.period_ticks>>7);
  auto next=(alarm+p.period_ticks)&mask;
  auto wait=distance(now,next);
  if (!wait || wait>=half) { wait=p.period_ticks; next=(now+wait)&mask; }
  return {false,pulse,wait<left ? next : p.deadline};
}
#undef TK_STUB_INLINE
} // namespace sensor::heartbeat
