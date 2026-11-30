#pragma once
#include <algorithm>
#include <array>
#include <cstdint>
#include <string>

namespace sensor {
using BatterySamples = std::array<int, 24>;

inline uint16_t estimate_battery_mv(BatterySamples samples, uint32_t scale_ppm) {
  constexpr size_t trim = 4;
  std::sort(samples.begin(), samples.end());
  const auto first = samples.begin() + trim;
  const auto last = samples.end() - trim;
  // Reject an absent/railed input or a series too noisy for battery gating.
  if (*first < 100 || last[-1] > 2500 || last[-1] - *first > 80) return 0;
  uint64_t sum = 0;
  for (auto sample = first; sample != last; ++sample) sum += *sample;
  const uint64_t divisor = (last - first) * 1000000ULL;
  const auto mv = (sum * scale_ppm + divisor / 2) / divisor;
  return mv <= UINT16_MAX ? static_cast<uint16_t>(mv) : 0;
}

uint16_t measure_battery_mv(uint32_t adc_scale_ppm, std::string &error);
}
