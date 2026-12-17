#pragma once
#include <algorithm>
#include <cstdint>
#include <cmath>
#include <string>
#include <string_view>
namespace sensor {
// Public-key computation uses the bootloader entropy source, which must
// not be enabled while RF or ADC is active. Cache success only.
template<class Prepare>
bool prepare_identity(bool key_valid, bool radio_active, bool &ready, Prepare prepare) {
  if (!key_valid) return false;
  if (ready) return true;
  if (radio_active || !prepare()) return false;
  ready = true;
  return true;
}
// Allow the battery input to settle after power-up or radio shutdown,
// without repeating a delay already spent on initialization.
inline uint32_t battery_settle_remaining_ms(int64_t elapsed_us) {
  if (elapsed_us <= 0) return 500;
  if (elapsed_us >= 500000) return 0;
  return static_cast<uint32_t>((500000 - elapsed_us + 999) / 1000);
}
// Wall time is sampled immediately before and after Deep Sleep, before any
// network clock correction. GPIO can wake the device before its timer expires.
inline uint64_t sleep_elapsed_s(int64_t started_us, int64_t woke_us) {
  return woke_us > started_us ? (woke_us - started_us) / 1000000 : 0;
}
inline bool valid_server_epoch(double value) {
  return std::isfinite(value) && value >= 1700000000.0 &&
         value <= 4102444800.0 && std::floor(value) == value;
}
// A persisted epoch is only a TLS bootstrap hint, never a measurement clock.
inline bool valid_clock_epoch(int64_t epoch) {
  return epoch >= 1700000000LL && epoch <= 4102444800LL;
}
inline bool retained_clock_valid(bool retained, int64_t epoch) {
  return retained && valid_clock_epoch(epoch);
}
inline bool valid_replay(double rewind, double ack, uint64_t device_ack, bool supported, bool replaying) {
  return supported && !replaying && device_ack > 1 &&
         std::isfinite(rewind) && std::floor(rewind) == rewind &&
         rewind >= 1 && rewind < static_cast<double>(device_ack) && rewind == ack;
}
inline bool valid_ack(double value, uint64_t first, uint64_t sent_end) {
  return value >= static_cast<double>(first) &&
         value <= static_cast<double>(sent_end) &&
         value == static_cast<double>(static_cast<uint64_t>(value));
}
inline uint32_t retry_delay(uint32_t send_s, uint32_t failures) {
  return std::min<uint32_t>(send_s, 3600u << std::min<uint32_t>(failures, 4));
}
// Bounded jitter reduces synchronized retries across a classroom fleet.
inline uint32_t retry_with_jitter(uint32_t delay, uint32_t ceiling, uint32_t entropy) {
  const uint32_t bound = std::min<uint32_t>(delay / 10, 300);
  return std::min<uint32_t>(ceiling, delay - entropy % (bound + 1));
}
inline uint32_t http_retry_pause_ms(unsigned attempt, uint32_t entropy) {
  return std::min<unsigned>(attempt, 3) * 250 + entropy % 201;
}
// USB enrollment and BOOT diagnostics have an extended, bounded radio
// budget. Normal battery operation keeps the configured limit.
inline uint32_t radio_budget_s(uint32_t configured, bool diagnostic) {
  return diagnostic ? std::max<uint32_t>(120, configured) : configured;
}
// Per-operation timeout may not exceed the shared radio budget.
inline int http_timeout_ms(int64_t remaining_us) {
  return static_cast<int>(std::max<int64_t>(1, std::min<int64_t>(15000, remaining_us / 1000)));
}
// All stages of one POST, from DNS to response body, share this deadline.
inline int64_t post_attempt_end(int64_t now_us, int64_t radio_end_us) {
  return std::min<int64_t>(radio_end_us, now_us + 12000000);
}
inline bool reconnect_before_post(bool has_ip, unsigned attempt, bool transport_failed,
                                  int64_t remaining_us) {
  return !has_ip || (attempt >= 3 && transport_failed && remaining_us >= 8000000);
}
// A complete response arriving after the radio deadline must not be applied.
inline bool http_accept_response(int status, bool complete, bool nonempty,
                                 bool radio_available, bool certificate_error) {
  return status == 200 && complete && nonempty && radio_available && !certificate_error;
}
inline bool http_token_equal(std::string_view token, std::string_view lower) {
  if (token.size() != lower.size()) return false;
  for (size_t i = 0; i < token.size(); ++i) {
    char c = token[i];
    if (c >= 'A' && c <= 'Z') c += 'a' - 'A';
    if (c != lower[i]) return false;
  }
  return true;
}
inline bool http_connection_close(std::string_view name, std::string_view value) {
  if (!http_token_equal(name, "connection")) return false;
  while (!value.empty()) {
    auto comma = value.find(',');
    auto option = value.substr(0, comma);
    while (!option.empty() && (option.front() == ' ' || option.front() == '\t')) option.remove_prefix(1);
    while (!option.empty() && (option.back() == ' ' || option.back() == '\t')) option.remove_suffix(1);
    if (http_token_equal(option, "close")) return true;
    if (comma == std::string_view::npos) break;
    value.remove_prefix(comma + 1);
  }
  return false;
}
inline bool http_keep_connection(int status, bool complete, bool nonempty,
                                 bool radio_available, bool certificate_error,
                                 bool closing = false) {
  return !closing && http_accept_response(status, complete, nonempty, radio_available, certificate_error);
}
// Only the idempotent sync request can be retried after an explicit rejection.
// A proxy 401 is not proof that the last saved registration is invalid.
template<class Send, class Renew>
std::string sync_with_renewal(bool &renewed, Send send, Renew renew) {
  bool rejected = false;
  auto response = send(rejected);
  if (!response.empty() || !rejected || renewed) return response;
  renewed = true;
  if (!renew()) return {};
  return send(rejected);
}
inline bool http_retryable(int status, bool body_not_attempted, bool replay_safe,
                           bool certificate_error) {
  if (certificate_error) return false;
  return (status <= 0 && (body_not_attempted || replay_safe)) ||
         (replay_safe && (status == 200 || status == 408 ||
                          status == 502 || status == 503 || status == 504));
}
// USB diagnostics also need to confirm that the server accepts missing voltage.
inline bool needs_bootstrap_after_sample(bool trusted_clock, bool measured,
                                         bool wifi_allowed, bool usb_powered) {
  return measured && wifi_allowed && (!trusted_clock || usb_powered);
}
// Derive the timestamp of this newly sampled record from authenticated UTC
// and a monotonic clock in the same boot. Never extrapolate across RESET.
inline int64_t sample_epoch(int64_t server_now, int64_t sampled_us, int64_t now_us) {
  if (sampled_us < 0 || now_us < sampled_us || server_now < 1700000000 ||
      server_now > 4102444800) return 0;
  const auto epoch = server_now - (now_us - sampled_us) / 1000000;
  return epoch >= 1700000000 ? epoch : 0;
}
// Radio deadlines belong to the RTC-retained monotonic uptime, never UTC.
// A failed bootstrap must not bypass the retry window on each measurement.
inline bool radio_due(uint64_t uptime, uint64_t next_send) {
  return uptime >= next_send;
}
inline uint64_t radio_next_send(uint64_t uptime, uint32_t delay) {
  return uptime + std::max<uint32_t>(1, delay);
}
struct SendSchedule {
  uint64_t next;
  uint32_t failures;
};
inline SendSchedule after_send(SendSchedule previous, bool scheduled, bool ok,
                               uint64_t uptime, uint32_t send_s, uint32_t next_interval,
                               bool waiting_for_authorization, uint32_t entropy = 0) {
  if (!scheduled) return previous;
  if (ok) return {radio_next_send(uptime, next_interval), 0};
  const uint32_t nominal = waiting_for_authorization ? 300 : retry_delay(send_s, previous.failures);
  const uint32_t delay = retry_with_jitter(nominal, waiting_for_authorization ? 300 : send_s, entropy);
  return {radio_next_send(uptime, delay), std::min<uint32_t>(previous.failures + 1, 4)};
}
// A durable ACK can coexist with a failed config checkpoint. Retry only on
// scheduled sends, with bounded backoff instead of a full daily/weekly wait.
inline SendSchedule after_config_failure(SendSchedule previous, bool scheduled,
                                         uint64_t uptime, uint32_t send_s, uint32_t entropy) {
  if (!scheduled) return previous;
  const auto delay = std::min<uint32_t>({send_s, 3600u, 300u << std::min<uint32_t>(previous.failures, 4)});
  return {radio_next_send(uptime, retry_with_jitter(delay, delay, entropy)),
          std::min<uint32_t>(previous.failures + 1, 4)};
}
// The optional Wi-Fi threshold can be disabled (0), but never bypass the
// configured battery cutoff when operating from a battery.
inline bool battery_wifi_allowed(uint16_t mv, uint32_t cutoff, uint32_t wifi_min) {
  return mv >= cutoff && mv <= 5000 && (wifi_min == 0 || mv >= wifi_min);
}
inline uint64_t reschedule_measurement(uint64_t next, uint64_t now,
                                       uint32_t old_interval, uint32_t interval,
                                       bool was_enabled, bool enabled) {
  if (!enabled || !next) return next;
  if (!was_enabled) return now;
  if (interval == old_interval) return next;
  const auto last = next >= old_interval ? next - old_interval : now;
  return last + interval;
}
inline uint32_t next_sleep_s(uint32_t interval, int64_t measurement_remaining,
                            bool wifi_allowed, int64_t next_send, int64_t now,
                            bool delivery_repeat = false) {
  uint32_t seconds = measurement_remaining > 0 ?
      static_cast<uint32_t>(std::min<int64_t>(interval, measurement_remaining)) : interval;
  if (wifi_allowed)
    seconds = static_cast<uint32_t>(std::min<int64_t>(seconds, std::max<int64_t>(1, next_send - now)));
  if (delivery_repeat) seconds = std::min<uint32_t>(seconds, 10);
  return std::max<uint32_t>(1, seconds);
}
// This gate is shared by normal work, provisioning and pending OTA diagnostics.
inline bool work_allowed(bool usb_connected, uint64_t elapsed,
                         uint64_t cool_until) {
  return !usb_connected && elapsed >= cool_until;
}
// Validate JSON doubles before casting to integers.
inline bool ota_integer(double value, uint32_t minimum, uint32_t maximum) {
  return std::isfinite(value) && value >= minimum && value <= maximum &&
         std::floor(value) == value;
}
inline bool ota_sha256(const std::string &sha) {
  return sha.size() == 64 && std::all_of(sha.begin(), sha.end(), [](char c) {
    return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f');
  });
}
inline bool ota_version(const std::string &version, uint32_t &result) {
  uint32_t value = 0, part = 0, digits = 0, components = 0;
  for (char c : version) {
    if (c >= '0' && c <= '9') {
      if (++digits > 3) return false;
      part = part * 10 + (c - '0');
    } else if (c == '.' && digits && components < 2) {
      value = value * 1000 + part;
      ++components;
      digits = part = 0;
    } else return false;
  }
  if (components != 2 || !digits) return false;
  result = value * 1000 + part;
  return true;
}
inline bool ota_upgrade(const std::string &running, const std::string &candidate) {
  uint32_t current = 0, target = 0;
  return ota_version(running, current) && ota_version(candidate, target) && target > current;
}
} // namespace sensor
